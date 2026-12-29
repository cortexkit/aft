use std::fs;
use std::sync::{Arc, RwLock};

use cortexkit_project_identity::{EnumerateReply, ResolveReply};
use serde_json::{json, Value};

use super::*;

mod history_policy;

thread_local! {
    static AFTER_PENDING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(super) fn after_pending_receipt() {
    if let Some(run) = AFTER_PENDING.with(|hook| hook.borrow_mut().take()) {
        run();
    }
}
use crate::agent_data::ProjectRegistry;
use crate::backup::BackupEntryKind;
use crate::checkpoint::CheckpointStore;

#[derive(Debug)]
struct Registry {
    project: RwLock<ResolveReply>,
    nested: RwLock<Option<(PathBuf, ResolveReply)>>,
}

impl ProjectRegistry for Registry {
    fn resolve(&self, path: &Path) -> Result<ResolveReply, String> {
        if let Some((_, reply)) = self
            .nested
            .read()
            .unwrap()
            .as_ref()
            .filter(|(root, _)| path.starts_with(root))
        {
            return Ok(reply.clone());
        }
        Ok(self.project.read().unwrap().clone())
    }

    fn enumerate(&self) -> Result<EnumerateReply, String> {
        let reply = self.project.read().unwrap();
        let Presence::Present(records) = &reply.root_records else {
            return Err("test registry has no root records".into());
        };
        if records.iter().all(|record| record.root_key.is_none()) {
            return Err("a local copy must not need portable root enumeration".into());
        }
        Ok(serde_json::from_value(
            json!({"workspaces":[],"generation":1,"incarnation":"fixture",
            "projects":[{"projectId":reply.project_id,"name":"benchmarks",
                "roots":records.iter().map(|record| &record.root).collect::<Vec<_>>(),
                "implicit":false,"refKind":"local","rootRecords":records}]}),
        )
        .unwrap())
    }
}

fn root_record(root: &Path) -> Value {
    json!({"root":root,"remotes":[],"identity":"bound","incarnation":null,
        "registrationEpoch":null,"approval":{"state":"approved","journalSeq":null}})
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    stores: NativeStores,
    registry: Arc<Registry>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("benchmarks");
        fs::create_dir(&root).unwrap();
        let registry = Arc::new(Registry {
            project: RwLock::new(Self::reply(&root, json!([root_record(&root)]))),
            nested: RwLock::new(None),
        });
        let stores = NativeStores::with_history_on(base.join("storage"), registry.clone(), None);
        Self {
            _temp: temp,
            root,
            stores,
            registry,
        }
    }

    fn reply(root: &Path, records: Value) -> ResolveReply {
        serde_json::from_value(json!({"projectId":"pj-0123456789abcdef","via":"root",
            "gone":false,"generation":1,"incarnation":"fixture","canonicalRoot":root,
            "rootRecords":records}))
        .unwrap()
    }

    fn undo(&self, harness: Harness) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir_for_harness(self.stores.storage_root.clone(), harness);
        store.set_portable_registry(self.registry.clone());
        store
    }

    fn checkpoints(&self, harness: Harness) -> CheckpointStore {
        let mut store = CheckpointStore::for_portable_history(
            self.stores.storage_root.clone(),
            &harness.storage_segment(),
        );
        store.set_portable_registry(self.registry.clone());
        store
    }

    fn seed(&self, path: &Path) {
        fs::write(path, b"checkpoint baseline").unwrap();
        self.checkpoints(Harness::Pi)
            .create_for_files("source", "saved", vec![path.to_path_buf()])
            .unwrap();
        fs::write(path, b"undo baseline").unwrap();
        let mut undo = self.undo(Harness::Pi);
        assert!(undo.snapshot("source", path, "edit").unwrap().is_some());
        fs::write(path, b"current").unwrap();
        undo.record_post_mutation_states();
    }

    fn seed_tombstone(&self, undo: &mut BackupStore, name: &str) -> PathBuf {
        let path = self.root.join(name);
        assert!(undo
            .snapshot_op_tombstone("source", name, &path, "create")
            .unwrap()
            .is_some());
        fs::write(&path, b"created file").unwrap();
        undo.record_post_mutation_states();
        path
    }

    fn seed_deleted_directory(&self, undo: &mut BackupStore, name: &str) {
        let path = self.root.join(name);
        fs::create_dir(&path).unwrap();
        assert!(undo
            .snapshot_directory_with_op("source", &path, "delete", name)
            .unwrap()
            .is_some());
        fs::remove_dir(&path).unwrap();
        undo.record_post_mutation_states();
    }

    fn copy(&self, folder: &Path) -> Result<Done, Error> {
        copy(
            &self.stores,
            serde_json::from_value(json!({"request_key":"copy","folder":folder,
                "from":{"harness":"pi","session":"source"},
                "to":{"harness":"broca","session":"target"}}))
            .unwrap(),
        )
    }

    /// Two session names whose histories share one of the lock files.
    fn sessions_with_a_shared_gate(&self) -> (String, String) {
        let undo = self.undo(Harness::Runner);
        let mut seen = std::collections::HashMap::new();
        (0..=64)
            .find_map(|i| {
                let session = format!("session-{i}");
                seen.insert(undo.session_gate_path_for_tests(&session), session.clone())
                    .map(|other| (other, session))
            })
            .expect("65 sessions on 64 gates")
    }

    fn assert_refused_without_writes(&self, folder: &Path) {
        assert!(matches!(
            self.copy(folder),
            Err(Error::Invalid("Folder is not in a registered project."))
        ));
        let storage = &self.stores.storage_root;
        assert!(!storage.join("runner").exists());
        assert!(fs::read_dir(storage.join("copy-session-receipts"))
            .unwrap()
            .all(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "json")));
    }

    fn assert_copied(&self, folder: &Path, path: &Path) {
        let expected = Done {
            undo_files: 1,
            undo_entries: 1,
            checkpoints: 1,
            ..Done::default()
        };
        assert_eq!(self.copy(folder).unwrap(), expected);
        assert_eq!(
            self.copy(folder).unwrap(),
            Done {
                already_done: true,
                ..expected
            }
        );
        assert_eq!(fs::read(path).unwrap(), b"current");
        self.undo(Harness::Runner)
            .restore_latest("target", path)
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"undo baseline");
        fs::write(path, b"current").unwrap();
        self.checkpoints(Harness::Runner)
            .restore("target", "saved")
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"checkpoint baseline");
    }
}

#[test]
fn copy_session_logs_one_completion_for_refusal_success_and_replay() {
    use aft_base::logging::capture_log_lines;

    let f = Fixture::new();
    f.seed(&f.root.join("edit.txt"));
    let mut undo = f.undo(Harness::Pi);
    f.seed_tombstone(&mut undo, "created.txt");
    f.seed_deleted_directory(&mut undo, "deleted-dir");

    let ((), lines) = capture_log_lines(|| {
        assert!(matches!(
            f.copy(Path::new("relative")),
            Err(Error::Invalid(_))
        ));
        assert!(!f.copy(&f.root).unwrap().already_done);
        assert!(f.copy(&f.root).unwrap().already_done);
    });
    let completions: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("agent_data copy_session done"))
        .collect();
    assert_eq!(completions.len(), 3, "{lines:?}");
    let prefix = concat!(
        "INFO agent_data copy_session done source_harness=\"pi\" source_session=\"source\" ",
        "dest_harness=\"broca\" dest_session=\"target\" "
    );
    for (line, backups, tombstones, checkpoints, skipped, outcome) in [
        (completions[0], 0, 0, 0, 0, "refused:invalid_params"),
        (completions[1], 1, 1, 1, 1, "ok"),
        (completions[2], 0, 0, 0, 0, "ok"),
    ] {
        let counts = format!(
            "{prefix}backups_copied={backups} tombstones={tombstones} directories=0 \
             checkpoints_copied={checkpoints} skipped={skipped} duration_ms="
        );
        let duration = line
            .strip_prefix(&counts)
            .unwrap_or_else(|| panic!("{line}"));
        let (duration, actual_outcome) = duration.split_once(" outcome=").unwrap();
        assert!(duration.parse::<u128>().is_ok(), "{line}");
        assert_eq!(actual_outcome, outcome);
    }
}

/// Run with `cargo test -p aft-edit --lib copy_session_timing -- --ignored --nocapture`.
/// Set `AFT_COPY_SESSION_BACKUPS` to override the default 500 content rows.
#[test]
#[ignore = "manual session-copy timing rehearsal"]
fn copy_session_timing() {
    const FILES: usize = 300;
    const TOMBSTONES: usize = 40;
    const DIRECTORIES: usize = 15;
    const CHECKPOINTS: usize = 3;

    let backups = std::env::var("AFT_COPY_SESSION_BACKUPS").map_or(500, |value| {
        value
            .parse::<usize>()
            .expect("AFT_COPY_SESSION_BACKUPS must be a positive integer")
    });
    assert!(
        (1..=crate::agent_data::snapshot::ENTRY_LIMIT - TOMBSTONES - DIRECTORIES)
            .contains(&backups),
        "content rows plus tombstone and directory rows must fit the copy entry limit"
    );

    let f = Fixture::new();
    let mut undo = f.undo(Harness::Pi);
    let files: Vec<_> = (0..FILES.min(backups))
        .map(|index| f.root.join(format!("edit-{index}.txt")))
        .collect();
    let policy = undo.policy();
    undo.set_policy(crate::backup::BackupPolicy {
        max_depth: policy.max_depth.max(backups.div_ceil(files.len())),
        ..policy
    });
    let content = |file, version| format!("content-{file}-{version}");
    for (file, path) in files.iter().enumerate() {
        fs::write(path, content(file, 0)).unwrap();
        for version in 1..=(backups - file).div_ceil(files.len()) {
            assert!(undo.snapshot("source", path, "edit").unwrap().is_some());
            fs::write(path, content(file, version)).unwrap();
            undo.record_post_mutation_states();
        }
    }
    let tombstones: Vec<_> = (0..TOMBSTONES)
        .map(|i| f.seed_tombstone(&mut undo, &format!("created-{i}.txt")))
        .collect();
    for i in 0..DIRECTORIES {
        f.seed_deleted_directory(&mut undo, &format!("deleted-dir-{i}"));
    }
    let mut checkpoints = Vec::new();
    let mut source_checkpoints = f.checkpoints(Harness::Pi);
    for i in 0..CHECKPOINTS {
        let name = format!("saved-{i}");
        let path = f.root.join(format!("{name}.txt"));
        fs::write(&path, &name).unwrap();
        source_checkpoints
            .create_for_files("source", &name, vec![path.clone()])
            .unwrap();
        fs::write(&path, b"current").unwrap();
        checkpoints.push((name, path));
    }

    let start = Instant::now();
    let done = f.copy(&f.root).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(
        done,
        Done {
            undo_files: files.len() + TOMBSTONES,
            undo_entries: backups + TOMBSTONES,
            checkpoints: CHECKPOINTS,
            dropped: DropCounts([("unsupported_kind".into(), DIRECTORIES as u64)].into()),
            already_done: false,
            omitted: None,
        }
    );
    let target = f.undo(Harness::Runner);
    let target_paths: BTreeSet<_> = target
        .try_tracked_files("target")
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        target_paths,
        files
            .iter()
            .chain(&tombstones)
            .map(|path| BackupStore::path_key(path))
            .collect()
    );
    for (file, path) in files.iter().enumerate() {
        let entries = target.try_history("target", path).unwrap();
        assert_eq!(
            entries.len(),
            (backups - file).div_ceil(files.len()),
            "{path:?}"
        );
        for (version, row) in entries.iter().enumerate() {
            assert_eq!(row.kind, BackupEntryKind::Content);
            assert_eq!(row.content().unwrap(), content(file, version));
        }
    }
    for path in &tombstones {
        let entries = target.try_history("target", path).unwrap();
        assert_eq!(entries.len(), 1, "{path:?}");
        assert_eq!(entries[0].kind, BackupEntryKind::Tombstone);
    }
    let mut target_checkpoints = f.checkpoints(Harness::Runner);
    assert_eq!(
        target_checkpoints.list("target").unwrap().len(),
        CHECKPOINTS
    );
    for (name, path) in checkpoints {
        let restored = target_checkpoints.restore("target", &name).unwrap();
        assert_eq!(restored.paths, [path.clone()]);
        assert_eq!(fs::read_to_string(path).unwrap(), name);
    }
    println!(
        "copy_session_timing: backups={backups} files={} tombstones={TOMBSTONES} \
         directories_skipped={DIRECTORIES} checkpoints={CHECKPOINTS} duration_ms={:.3}",
        files.len(),
        elapsed.as_secs_f64() * 1_000.0
    );
}

#[test]
fn copy_keyless_root_restores_history_after_same_key_was_refused() {
    let f = Fixture::new();
    let path = f.root.join("edit.txt");
    f.seed(&path);
    f.registry.project.write().unwrap().gone = true;
    f.assert_refused_without_writes(&f.root);
    f.registry.project.write().unwrap().gone = false;
    f.assert_copied(&f.root, &path);
}

#[test]
fn copy_restores_a_checkpoint_from_the_automatic_checkpoint_folder() {
    let f = Fixture::new();
    let path = f.root.join("edit.txt");
    let name = "external-change-edit.txt-1700000000000000000";
    fs::write(&path, "saved bytes").unwrap();
    let created = f
        .checkpoints(Harness::Pi)
        .create_before_undo("source", name, vec![path.clone()])
        .unwrap();
    assert!(created
        .storage_path
        .unwrap()
        .starts_with(f.stores.storage_root.join("pi/automatic-checkpoints")));
    fs::write(&path, "cut-time bytes").unwrap();

    assert_eq!(f.copy(&f.root).unwrap().checkpoints, 1);
    let restored = f
        .checkpoints(Harness::Runner)
        .restore("target", name)
        .unwrap();
    assert!(restored
        .storage_path
        .unwrap()
        .starts_with(f.stores.storage_root.join("runner/automatic-checkpoints")));
    assert_eq!(fs::read_to_string(path).unwrap(), "saved bytes");
}

#[test]
fn agent_history_needs_no_copy_unless_another_agent_or_other_history_is_involved() {
    use crate::backup::namespace::{Access, AgentHistory, HeadRoute, Namespace};

    for (source, target, source_has_history, moves, enabled) in [
        // The new session of a switch is registered at its first edit.
        (Some("a"), None, false, true, true),
        (None, Some("a"), false, true, true),
        (None, Some("a"), true, false, true),
        (Some("a"), Some("b"), false, false, true),
        (Some("a"), Some("a"), false, true, true),
        (Some("a"), None, false, true, false),
        (Some("a"), Some("b"), false, false, false),
        (Some("a"), Some("a"), false, true, false),
    ] {
        let mut f = Fixture::new();
        if source_has_history {
            f.seed(&f.root.join("edit.txt"));
        }
        let root = &f.stores.storage_root;
        fs::create_dir_all(root).unwrap();
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&root.join("aft.db")).unwrap(),
        ));
        for (agent, harness, session, epoch) in [
            (source, Harness::Pi, "source", 1),
            (target, Harness::Runner, "target", 2),
        ] {
            if let Some(agent) = agent {
                let route = HeadRoute {
                    native: Namespace::native(&harness, session),
                    agent,
                    owner: "owner".into(),
                    scope_ref: "scope",
                    epoch,
                };
                drop(AgentHistory::enter(root, &db, &route, Access::Write).unwrap());
            }
        }
        f.stores = NativeStores::new(
            root.clone(),
            f.registry.clone(),
            Some(db),
            Arc::default(),
            move |_, _| crate::backup::boundary::HistoryAdmission::legacy(enabled),
        );
        // The folder that an agent gets for itself isn't in a registered project.
        let own_folder = f.root.with_file_name("own-folder");
        fs::create_dir(&own_folder).unwrap();
        *f.registry.project.write().unwrap() = Fixture::reply(&own_folder, json!([]));
        let done = f.copy(&own_folder);
        if moves {
            assert!(done.unwrap().already_done, "{source:?} -> {target:?}");
        } else {
            assert!(
                matches!(done, Err(Error::AgentBoundary)),
                "{source:?} -> {target:?}: {done:?}"
            );
        }
    }
}

/// The copy used to find its own lock and answer "busy" on every retry.
#[test]
fn copy_works_between_two_sessions_with_the_same_lock_file() {
    let f = Fixture::new();
    let (source, target) = f.sessions_with_a_shared_gate();
    let path = f.root.join("file.txt");
    fs::write(&path, b"before").unwrap();
    let mut undo = f.undo(Harness::Runner);
    assert!(undo.snapshot(&source, &path, "edit").unwrap().is_some());
    fs::write(&path, b"after").unwrap();
    undo.record_post_mutation_states();
    drop(undo);

    let done = copy(
        &f.stores,
        serde_json::from_value(json!({"request_key":"copy","folder":f.root,
            "from":{"harness":"opencode2","session":source},
            "to":{"harness":"broca","session":target}}))
        .unwrap(),
    )
    .unwrap();

    assert_eq!(done.undo_entries, 1);
    f.undo(Harness::Runner)
        .restore_latest(&target, &path)
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"before");
}

#[test]
fn copy_uses_the_matching_root_in_a_mixed_project() {
    for keyed in [false, true] {
        let f = Fixture::new();
        let other = f.root.with_file_name("keyed");
        fs::create_dir(&other).unwrap();
        let mut keyed_record = root_record(&other);
        keyed_record["rootKey"] = json!({"kind":"label","rootKey":"checkout"});
        keyed_record["identity"] = json!("unbound");
        *f.registry.project.write().unwrap() =
            Fixture::reply(&f.root, json!([root_record(&f.root), keyed_record]));
        let root = if keyed { &other } else { &f.root };
        let folder = root.join("nested");
        fs::create_dir(&folder).unwrap();
        let path = root.join("edit.txt");
        f.seed(&path);
        f.assert_copied(&folder, &path);
    }
}

#[test]
fn keyless_copy_exports_keyed_siblings_but_drops_other_keyless_roots() {
    let f = Fixture::new();
    let keyed = f.root.with_file_name("keyed");
    let keyless = f.root.with_file_name("other-keyless");
    let mut keyed_record = root_record(&keyed);
    keyed_record["rootKey"] = json!({"kind":"label","rootKey":"checkout"});
    *f.registry.project.write().unwrap() = Fixture::reply(
        &f.root,
        json!([root_record(&f.root), keyed_record, root_record(&keyless)]),
    );

    let mut source = f.undo(Harness::Pi);
    for (root, op) in [
        (&f.root, "selected"),
        (&keyed, "keyed"),
        (&keyless, "keyless"),
    ] {
        fs::create_dir_all(root).unwrap();
        let path = root.join("edit.txt");
        fs::write(&path, b"undo baseline").unwrap();
        assert!(source
            .snapshot_with_op("source", &path, "edit", Some(op))
            .unwrap()
            .is_some());
        fs::write(&path, b"current").unwrap();
        source.record_post_mutation_states();
    }

    assert_eq!(
        f.copy(&f.root).unwrap(),
        Done {
            undo_files: 2,
            undo_entries: 2,
            dropped: DropCounts([("machine_local_path".into(), 1)].into()),
            ..Done::default()
        }
    );
    let target = f.undo(Harness::Runner);
    for root in [&f.root, &keyed] {
        assert_eq!(
            target.disk_history_count("target", &root.join("edit.txt")),
            1
        );
    }
    assert_eq!(
        target.disk_history_count("target", &keyless.join("edit.txt")),
        0
    );
}

#[test]
fn copy_from_an_unregistered_folder_succeeds_when_there_is_nothing_to_copy() {
    let f = Fixture::new();
    let folder = f.root.parent().unwrap();
    assert_eq!(f.copy(folder).unwrap(), Done::default());
    assert!(f.copy(folder).unwrap().already_done);
    assert!(!f.stores.storage_root.join("runner").exists());
}

#[test]
fn copy_refuses_an_outside_folder_and_unusable_root_records() {
    let f = Fixture::new();
    f.seed(&f.root.join("edit.txt"));
    f.assert_refused_without_writes(f.root.parent().unwrap());

    for (field, value) in [
        ("rootKeyMismatch", json!(true)),
        ("approval", json!({"state":"unapproved","journalSeq":null})),
        ("identity", json!("replaced")),
    ] {
        let mut record = root_record(&f.root);
        record["rootKey"] = json!({"kind":"label","rootKey":"checkout"});
        record[field] = value;
        *f.registry.project.write().unwrap() = Fixture::reply(&f.root, json!([record]));
        f.assert_refused_without_writes(&f.root);
    }

    let mut reply = Fixture::reply(&f.root, json!([root_record(&f.root)]));
    reply.project_id.clear();
    *f.registry.project.write().unwrap() = reply;
    f.assert_refused_without_writes(&f.root);

    let mut reply = Fixture::reply(&f.root, json!([]));
    reply.root_records = Presence::Missing;
    *f.registry.project.write().unwrap() = reply;
    f.assert_refused_without_writes(&f.root);
}

#[test]
fn keyless_history_remains_machine_local_for_portable_export() {
    let f = Fixture::new();
    f.seed(&f.root.join("edit.txt"));

    let mut drops = DropCounts::default();
    assert!(f
        .undo(Harness::Pi)
        .export_portable_undo("source", f.registry.as_ref(), &mut drops)
        .unwrap()
        .is_empty());
    assert!(f
        .checkpoints(Harness::Pi)
        .export_portable_checkpoints("source", f.registry.as_ref(), &mut drops)
        .unwrap()
        .is_empty());
    assert_eq!(drops.0, [("machine_local_path".into(), 2)].into());
}

#[test]
fn keyless_copy_resumes_after_partial_publication() {
    let f = Fixture::new();
    let path = f.root.join("edit.txt");
    f.seed(&path);
    let blocker = f
        .stores
        .storage_root
        .join("runner/checkpoints")
        .join(crate::backup::hash_session("target"))
        .join("saved");
    fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    fs::write(&blocker, b"blocks checkpoint publication").unwrap();
    assert!(matches!(f.copy(&f.root), Err(Error::Unavailable(_))));
    assert_eq!(
        f.undo(Harness::Runner).disk_history_count("target", &path),
        1
    );
    fs::remove_file(blocker).unwrap();
    f.assert_copied(&f.root, &path);
}

mod local_restore {
    use super::*;

    enum Restore {
        Undo,
        Checkpoint,
    }

    fn assert_refused(restore: Restore, change_registry: impl FnOnce(&Fixture, &Path)) {
        let f = Fixture::new();
        let nested = f.root.join("nested");
        fs::create_dir(&nested).unwrap();
        let path = nested.join("edit.txt");
        f.seed(&path);
        assert_eq!(
            f.copy(&f.root).unwrap(),
            Done {
                undo_files: 1,
                undo_entries: 1,
                checkpoints: 1,
                ..Done::default()
            }
        );

        let original = f.registry.project.read().unwrap().clone();
        change_registry(&f, &nested);
        let restore_target = || match restore {
            Restore::Undo => f
                .undo(Harness::Runner)
                .restore_latest("target", &path)
                .map(|_| ()),
            Restore::Checkpoint => f
                .checkpoints(Harness::Runner)
                .restore("target", "saved")
                .map(|_| ()),
        };
        let result = restore_target();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"current",
            "refused restore wrote the working file"
        );
        let error = result.unwrap_err();
        assert!(
            matches!(&error, crate::error::AftError::IoError { message, .. } if message.contains("root_unknown")),
            "expected the local root rejection, got {error:?}"
        );

        *f.registry.project.write().unwrap() = original;
        *f.registry.nested.write().unwrap() = None;
        restore_target().unwrap();
        let expected = match restore {
            Restore::Undo => b"undo baseline".as_slice(),
            Restore::Checkpoint => b"checkpoint baseline".as_slice(),
        };
        assert_eq!(fs::read(&path).unwrap(), expected);
    }

    fn withdraw_approval(f: &Fixture, _: &Path) {
        let mut reply = f.registry.project.write().unwrap();
        let Presence::Present(records) = &mut reply.root_records else {
            unreachable!("fixture supplies a root record");
        };
        records[0].approval.state = cortexkit_project_identity::ApprovalState::Unapproved;
    }

    fn mark_gone(f: &Fixture, _: &Path) {
        f.registry.project.write().unwrap().gone = true;
    }

    fn reassign_root(f: &Fixture, _: &Path) {
        f.registry.project.write().unwrap().project_id = "pj-different-owner".into();
    }

    fn claim_nested_for_another_project(f: &Fixture, nested: &Path) {
        let mut reply = Fixture::reply(nested, json!([root_record(nested)]));
        reply.project_id = "pj-nested-owner".into();
        *f.registry.nested.write().unwrap() = Some((nested.to_path_buf(), reply));
    }

    fn register_nested_in_same_project(f: &Fixture, nested: &Path) {
        let reply = Fixture::reply(nested, json!([root_record(&f.root), root_record(nested)]));
        *f.registry.nested.write().unwrap() = Some((nested.to_path_buf(), reply));
    }

    #[test]
    fn undo_refuses_withdrawn_approval() {
        assert_refused(Restore::Undo, withdraw_approval);
    }

    #[test]
    fn checkpoint_refuses_withdrawn_approval() {
        assert_refused(Restore::Checkpoint, withdraw_approval);
    }

    #[test]
    fn undo_refuses_gone_project() {
        assert_refused(Restore::Undo, mark_gone);
    }

    #[test]
    fn checkpoint_refuses_gone_project() {
        assert_refused(Restore::Checkpoint, mark_gone);
    }

    #[test]
    fn undo_refuses_reassigned_root() {
        assert_refused(Restore::Undo, reassign_root);
    }

    #[test]
    fn checkpoint_refuses_reassigned_root() {
        assert_refused(Restore::Checkpoint, reassign_root);
    }

    #[test]
    fn undo_refuses_nested_root_claimed_by_another_project() {
        assert_refused(Restore::Undo, claim_nested_for_another_project);
    }

    #[test]
    fn checkpoint_refuses_nested_root_claimed_by_another_project() {
        assert_refused(Restore::Checkpoint, claim_nested_for_another_project);
    }

    #[test]
    fn undo_refuses_nested_root_registered_in_same_project() {
        assert_refused(Restore::Undo, register_nested_in_same_project);
    }

    #[test]
    fn checkpoint_refuses_nested_root_registered_in_same_project() {
        assert_refused(Restore::Checkpoint, register_nested_in_same_project);
    }
}

//! Archiving an agent to a file and restoring it (agent-data 0.4.x): the
//! archive form of `release`, and `import`, `activate` and `abort` carrying
//! the archived cut as `sourceCutId`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cortexkit_role_agent_data::{
    errors::{ErrorBody, RefusalCode},
    release::ReleaseTarget,
};
use serde_json::{json, Value};

use super::door_tests::MemoryDoor;
use super::native::NativeStores;
use super::participant::{
    Participant, ResolvedSession, SessionActivity, SessionBarrier, SessionStores,
};
use super::tests::{FixtureResolver, Registry};
use crate::backup::BackupStore;
use crate::checkpoint::CheckpointStore;
use crate::harness::Harness;

/// The cut the agent was archived under; a restore names it as `sourceCutId`.
const ARCHIVE_CUT: &str = "7f3a9c2e5b8d41f6a0c3e9b7d2f84a15";
/// The archive file's id, deliberately different from the cut id.
const ARCHIVE_ID: &str = "fedcba9876543210fedcba9876543210";
/// A restore's own cut, which keys its steps.
const RESTORE_CUT: &str = "0123456789abcdef0123456789abcdef";
const SECOND_RESTORE_CUT: &str = "00112233445566778899aabbccddeeff";
const SESSION_REF: &str = "abcdef0123456789abcdef0123456789";
const ENTORHINAL: &str = "reserved:entorhinal";

/// Records what the participant asks of the session barrier, in order.
#[derive(Clone, Default)]
struct Ledger(Arc<Mutex<Vec<String>>>);

impl Ledger {
    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }
}

struct LedgerActivity(Ledger);
struct LedgerBarrier(Ledger);

impl SessionActivity for LedgerActivity {
    fn acquire(&self, _: &[ResolvedSession]) -> Result<Box<dyn SessionBarrier + '_>, String> {
        Ok(Box::new(LedgerBarrier(self.0.clone())))
    }
}

impl SessionBarrier for LedgerBarrier {
    fn busy(&self, _: &ResolvedSession) -> cortexkit_role_agent_data::busy::BusyEntry {
        cortexkit_role_agent_data::busy::BusyEntry::new(
            cortexkit_role_agent_data::busy::BusyState::Idle,
        )
    }
    fn freeze(&mut self, cut: &str, _: &[ResolvedSession]) -> Result<(), String> {
        self.0.push(format!("freeze {cut}"));
        Ok(())
    }
    fn abort(&mut self, cut: &str, _: &[ResolvedSession]) -> Result<(), String> {
        self.0.push(format!("abort {cut}"));
        Ok(())
    }
    fn release(
        &mut self,
        cut: &str,
        _: &[ResolvedSession],
        target: &ReleaseTarget,
    ) -> Result<bool, String> {
        self.0.push(match target {
            ReleaseTarget::Archive { archive } => {
                format!("release {cut} archive {}", archive.as_str())
            }
            ReleaseTarget::Holder { holder, .. } => format!("release {cut} holder {holder}"),
            _ => format!("release {cut} unknown target"),
        });
        // The tombstone is recorded, but AFT does not yet block later local
        // writes, so the release reports that it is not enforced.
        Ok(false)
    }
    fn activate(&mut self, cut: &str, _: &[ResolvedSession]) -> Result<(), String> {
        self.0.push(format!("activate {cut}"));
        Ok(())
    }
}

/// One computer's AFT: its project checkout, history storage and participant.
struct Computer {
    file: PathBuf,
    storage: PathBuf,
    identity: ResolvedSession,
    registry: Arc<Registry>,
    stores: Arc<NativeStores>,
    ledger: Ledger,
    participant: Participant,
}

impl Computer {
    /// `history` gives the session one undo entry for `file.txt` before any
    /// move, so the computer holds data from before the archive.
    fn new(temp: &Path, name: &str, door: &MemoryDoor, history: bool) -> Self {
        let root = temp.join(format!("{name}-repo"));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let storage = temp.join(format!("{name}-storage"));
        let file = root.join("file.txt");
        if history {
            std::fs::write(&file, "old bytes").unwrap();
            let mut backups = BackupStore::new();
            backups.set_storage_dir_for_harness(storage.clone(), Harness::Pi);
            backups
                .snapshot_with_op("session", &file, "edit", Some("one"))
                .unwrap();
            std::fs::write(&file, "baseline").unwrap();
            backups.record_post_mutation_states();
        } else {
            std::fs::write(&file, "baseline").unwrap();
        }
        Self::open(root, storage, door)
    }

    /// Like `new` with history, plus what an archive leaves out and a
    /// checkpoint of many files. `file.txt`'s undo stack starts with a
    /// hard-link entry, a kind export skips, below the portable entry.
    /// The checkpoint lists its files from a hash map, so two reads of the
    /// stores give them in different orders and numbers.
    fn layered(temp: &Path, name: &str, door: &MemoryDoor) -> Self {
        let root = temp.join(format!("{name}-repo"));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let storage = temp.join(format!("{name}-storage"));
        let file = root.join("file.txt");
        std::fs::write(&file, "old bytes").unwrap();
        let mut backups = BackupStore::new();
        backups.set_storage_dir_for_harness(storage.clone(), Harness::Pi);
        backups
            .snapshot_hard_link_with_op("session", &file, &root.join("link.txt"), "link", "zero")
            .unwrap()
            .unwrap();
        backups
            .snapshot_with_op("session", &file, "edit", Some("one"))
            .unwrap();
        std::fs::write(&file, "baseline").unwrap();
        backups.record_post_mutation_states();
        let parts = (0..12)
            .map(|index| {
                let part = root.join(format!("part-{index}.txt"));
                std::fs::write(&part, format!("part {index}")).unwrap();
                part
            })
            .collect();
        let mut checkpoints = CheckpointStore::new();
        checkpoints.set_storage_dir_for_harness(storage.clone(), Harness::Pi);
        checkpoints
            .create_for_files("session", "parts", parts)
            .unwrap();
        Self::open(root, storage, door)
    }

    /// This computer after its checkout moved to `{name}-repo`. The history
    /// storage, closed copies included, stays where it was, and the registry
    /// now lists the checkout at its new place under the same root key.
    fn moved(self, temp: &Path, name: &str, door: &MemoryDoor) -> Self {
        let root = temp.join(format!("{name}-repo"));
        std::fs::rename(&self.identity.project_root, &root).unwrap();
        Self::open(root.canonicalize().unwrap(), self.storage, door)
    }

    fn open(root: PathBuf, storage: PathBuf, door: &MemoryDoor) -> Self {
        let file = root.join("file.txt");
        let registry = Arc::new(Registry {
            roots: vec![root.clone()],
        });
        let identity = ResolvedSession {
            agent_id: None,
            registered_ref: SESSION_REF.into(),
            project_root: root,
            harness: "pi".into(),
            session: "session".into(),
            storage_harness: Harness::Pi,
        };
        let stores = Arc::new(NativeStores {
            storage_root: storage.clone(),
            registry: registry.clone(),
            database: None,
        });
        let ledger = Ledger::default();
        let participant = Participant::new(
            storage.join("agent-data"),
            Arc::new(FixtureResolver(identity.clone())),
            Arc::new(LedgerActivity(ledger.clone())),
            stores.clone(),
            registry.clone(),
            Arc::new(door.engram()),
        );
        Self {
            file,
            storage,
            identity,
            registry,
            stores,
            ledger,
            participant,
        }
    }

    fn call(&self, method: &str, params: &Value) -> Result<Value, ErrorBody> {
        self.participant.handle(ENTORHINAL, method, params)
    }

    fn generation(&self) -> String {
        self.stores.generation(&self.identity).unwrap()
    }

    /// Undoes the newest edit to `file.txt` and returns the file's bytes.
    fn undo_latest(&self) -> Vec<u8> {
        let mut backups = BackupStore::new();
        backups.set_storage_dir_for_harness(self.storage.clone(), Harness::Pi);
        backups.set_portable_registry(self.registry.clone());
        backups.restore_latest("session", &self.file).unwrap();
        std::fs::read(&self.file).unwrap()
    }

    /// How many undo entries the stores hold for `path`.
    fn undo_depth(&self, path: &Path) -> usize {
        let mut backups = BackupStore::new();
        backups.set_storage_dir_for_harness(self.storage.clone(), Harness::Pi);
        backups.try_history("session", path).unwrap().len()
    }

    fn closed_copy_dir(&self) -> PathBuf {
        self.storage.join("agent-data").join(ARCHIVE_CUT)
    }
}

fn refs() -> Value {
    json!([{"ref_kind":"pi-session","ref":SESSION_REF}])
}

fn cut(cut: &str) -> Value {
    json!({"refs":refs(),"cutId":cut})
}

fn restore(cut: &str, source: &str) -> Value {
    json!({"refs":refs(),"cutId":cut,"sourceCutId":source})
}

fn archive_release() -> Value {
    json!({"refs":refs(),"cutId":ARCHIVE_CUT,"archive":ARCHIVE_ID})
}

/// Archives the agent from `source`: prepare, export, entorhinal seals the
/// cut, then release to the archive file. Returns the prepared item.
fn archive(source: &Computer, door: &MemoryDoor) -> Value {
    let prepared = source
        .call("agent_data.prepare", &cut(ARCHIVE_CUT))
        .unwrap();
    source.call("agent_data.export", &cut(ARCHIVE_CUT)).unwrap();
    door.entorhinal_seal(ARCHIVE_CUT, SESSION_REF, 0);
    assert_eq!(
        source
            .call("agent_data.release", &archive_release())
            .unwrap(),
        json!({"enforced":false})
    );
    prepared["items"][0].clone()
}

fn assert_item_matches_cut(imported: &Value, prepared: &Value) {
    let item = &imported["items"][0];
    assert_eq!(item["sessionRef"], SESSION_REF);
    assert_eq!(item["endOffset"], prepared["endOffset"]);
    assert_eq!(item["digest"], prepared["digest"]);
}

#[test]
fn describe_declares_archive_and_the_stream_format_prepare_writes() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let reply = source.call("agent_data.describe", &json!({})).unwrap();
    let typed: cortexkit_role_agent_data::describe::DescribeReply =
        serde_json::from_value(reply.clone()).unwrap();
    assert!(typed.archive);
    let formats = typed.formats.expect("describe declares formats");
    assert_eq!(formats.reads, ["aft-session/v1"]);
    for kind in ["opencode-session", "pi-session"] {
        assert_eq!(formats.writes[kind], "aft-session/v1", "{kind}");
    }
    let prepared = source
        .call("agent_data.prepare", &cut(ARCHIVE_CUT))
        .unwrap();
    assert_eq!(prepared["items"][0]["format"], "aft-session/v1");
}

#[test]
fn archive_release_records_the_archive_and_keeps_the_copy() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let before = source.generation();
    archive(&source, &door);
    assert_eq!(
        source.ledger.entries().last().unwrap(),
        &format!("release {ARCHIVE_CUT} archive {ARCHIVE_ID}")
    );
    assert_eq!(
        source.call("agent_data.status", &cut(ARCHIVE_CUT)).unwrap(),
        json!({"step":"released"})
    );
    // A lost reply is answered again; another target or archive id is not.
    assert_eq!(
        source
            .call("agent_data.release", &archive_release())
            .unwrap(),
        json!({"enforced":false})
    );
    let mut other_archive = archive_release();
    other_archive["archive"] = json!("0123456789abcdef0123456789abcdef");
    let holder = json!({"refs":refs(),"cutId":ARCHIVE_CUT,"holder":"ada-mbp-7c1e"});
    for changed in [other_archive, holder] {
        assert_eq!(
            source
                .call("agent_data.release", &changed)
                .unwrap_err()
                .code,
            RefusalCode::IdReused
        );
    }
    // The tombstone hides the local copy; it does not delete it.
    assert_eq!(source.generation(), before);
    assert!(source.closed_copy_dir().join("source-0.bin").exists());
}

#[test]
fn restore_with_source_cut_reopens_the_closed_copy() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let prepared = archive(&source, &door);
    let before = source.generation();

    let diverged = source
        .call("agent_data.diverged", &cut(RESTORE_CUT))
        .unwrap();
    assert_eq!(diverged, json!({"refs":[{"state":"at_cut"}]}));
    assert_eq!(
        source
            .call("agent_data.diverged", &restore(RESTORE_CUT, ARCHIVE_CUT))
            .unwrap_err()
            .code,
        RefusalCode::InvalidRequest
    );

    // The restore cut is never sealed in the door here, so an import that read
    // it would be refused cut_not_ready: success proves the closed copy was used.
    let imported = source
        .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    assert_item_matches_cut(&imported, &prepared);
    assert_eq!(
        source
            .call(
                "agent_data.activate",
                &restore(RESTORE_CUT, SECOND_RESTORE_CUT)
            )
            .unwrap_err()
            .code,
        RefusalCode::InvalidRequest
    );
    assert_eq!(
        source
            .call("agent_data.activate", &restore(RESTORE_CUT, ARCHIVE_CUT))
            .unwrap(),
        json!({})
    );
    assert_eq!(
        source.ledger.entries().last().unwrap(),
        &format!("activate {RESTORE_CUT}")
    );
    // Reopening publishes nothing: the history is exactly what was archived.
    assert_eq!(source.generation(), before);
    assert_eq!(source.undo_latest(), b"old bytes");
}

#[test]
fn restore_after_the_checkout_moved_publishes_history_at_the_new_paths() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::layered(temp.path(), "source", &door);
    let prepared = archive(&source, &door);
    let old_file = source.file.clone();
    let source = source.moved(temp.path(), "relocated", &door);
    let before = source.generation();

    // Moving the checkout leaves the history storage as it was, so the closed
    // copy still counts: the restore cut is never sealed in the door, and
    // import succeeds only by reopening the copy.
    let imported = source
        .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    assert_item_matches_cut(&imported, &prepared);
    source
        .call("agent_data.activate", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    // The stores held the history under the old checkout's paths, so
    // activation published it again at the new ones, and undo works there.
    assert_ne!(source.generation(), before);
    assert_eq!(source.undo_depth(&source.file), 1);
    assert_eq!(source.undo_latest(), b"old bytes");
    // Publishing writes only the new paths: the full stack held at the old
    // path, the entry export skipped included, is still there.
    assert_eq!(source.undo_depth(&old_file), 2);
}

#[test]
fn restore_in_place_keeps_history_however_the_stores_list_it() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::layered(temp.path(), "source", &door);
    let prepared = archive(&source, &door);
    let before = source.generation();
    assert_eq!(source.undo_depth(&source.file), 2);

    let imported = source
        .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    assert_item_matches_cut(&imported, &prepared);
    source
        .call("agent_data.activate", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    // Activation reads the stores again, and that read lists the
    // checkpoint's files in another order than the archived one did. Nothing
    // moved, so nothing is published: publishing would have replaced
    // `file.txt`'s stack with only its portable entry, losing the older
    // entry export skipped.
    assert_eq!(source.generation(), before);
    assert_eq!(source.undo_depth(&source.file), 2);
    assert_eq!(source.undo_latest(), b"old bytes");
}

#[test]
fn restore_without_a_closed_copy_imports_the_restored_cut() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let prepared = archive(&source, &door);
    // Engram imports the archive file under the restore's own cut id, with
    // the stream's original sessionRef, end and digest.
    door.entorhinal_seal(RESTORE_CUT, SESSION_REF, 0);

    for (name, params) in [
        ("named", restore(RESTORE_CUT, ARCHIVE_CUT)),
        ("unnamed", cut(RESTORE_CUT)),
    ] {
        let receiver = Computer::new(temp.path(), name, &door, false);
        assert_eq!(
            receiver
                .call("agent_data.diverged", &cut(RESTORE_CUT))
                .unwrap(),
            json!({"refs":[{"state":"at_cut"}]}),
            "{name}"
        );
        let imported = receiver.call("agent_data.import", &params).unwrap();
        assert_item_matches_cut(&imported, &prepared);
        receiver.call("agent_data.activate", &params).unwrap();
        assert_eq!(receiver.undo_latest(), b"old bytes", "{name}");
    }

    // A cut released to another computer is not an archive: a restore naming
    // it reads the door, which has not published this restore cut.
    let other_door = MemoryDoor::aft();
    let moved = Computer::new(temp.path(), "moved", &other_door, true);
    moved.call("agent_data.prepare", &cut(ARCHIVE_CUT)).unwrap();
    moved.call("agent_data.export", &cut(ARCHIVE_CUT)).unwrap();
    moved
        .call(
            "agent_data.release",
            &json!({"refs":refs(),"cutId":ARCHIVE_CUT,"holder":"ada-mbp-7c1e"}),
        )
        .unwrap();
    assert_eq!(
        moved
            .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
            .unwrap_err()
            .code,
        RefusalCode::CutNotReady
    );
}

#[test]
fn abort_after_restore_import_keeps_pre_archive_data() {
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let prepared = archive(&source, &door);
    let before = source.generation();
    door.entorhinal_seal(RESTORE_CUT, SESSION_REF, 0);

    source
        .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    assert_eq!(
        source
            .call("agent_data.abort", &restore(RESTORE_CUT, ARCHIVE_CUT))
            .unwrap(),
        json!({})
    );
    assert_eq!(
        source.ledger.entries().last().unwrap(),
        &format!("abort {RESTORE_CUT}")
    );
    assert_eq!(source.generation(), before);
    assert!(source.closed_copy_dir().join("source-0.bin").exists());
    assert_eq!(
        source.call("agent_data.status", &cut(ARCHIVE_CUT)).unwrap(),
        json!({"step":"released"})
    );
    // The closed copy survives the abort, so a later restore still reopens it.
    let again = source
        .call(
            "agent_data.import",
            &restore(SECOND_RESTORE_CUT, ARCHIVE_CUT),
        )
        .unwrap();
    assert_item_matches_cut(&again, &prepared);

    // A receiver that read the restored cut from the door publishes nothing
    // when the restore is aborted after import.
    let fresh = Computer::new(temp.path(), "fresh", &door, false);
    let fresh_before = fresh.generation();
    fresh
        .call("agent_data.import", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    fresh
        .call("agent_data.abort", &restore(RESTORE_CUT, ARCHIVE_CUT))
        .unwrap();
    assert_eq!(fresh.generation(), fresh_before);
    assert_eq!(std::fs::read(&fresh.file).unwrap(), b"baseline");
}

fn vector_file(name: &str) -> Value {
    serde_json::from_str(cortexkit_role_agent_data::vectors::file(name).unwrap()).unwrap()
}

#[test]
fn archive_and_restore_vectors_decode_for_every_op_aft_handles() {
    use cortexkit_role_agent_data::request::Request;
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let computer = Computer::new(temp.path(), "vectors", &door, false);
    let requests = vector_file("requests.json");
    let mut restore_ops = std::collections::BTreeSet::new();
    let mut archive_releases = 0;
    for vector in requests["requests"].as_array().unwrap() {
        let method = vector["method"].as_str().unwrap();
        let decoded = Request::decode(method, &vector["params"]).unwrap();
        match &decoded {
            Request::Import(request) | Request::Activate(request) | Request::Abort(request)
                if request.source_cut_id.is_some() =>
            {
                assert_eq!(decoded.params(), vector["params"], "{}", vector["name"]);
                restore_ops.insert(method.to_owned());
            }
            Request::Release(release) => {
                if let ReleaseTarget::Archive { archive } = &release.target {
                    assert_eq!(Some(archive.as_str()), vector["params"]["archive"].as_str());
                    archive_releases += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        restore_ops.into_iter().collect::<Vec<_>>(),
        [
            "agent_data.abort",
            "agent_data.activate",
            "agent_data.import"
        ]
    );
    assert_eq!(archive_releases, 2);
    // Every malformed request is refused by AFT's own participant before it
    // reads any state.
    for vector in requests["refused"].as_array().unwrap() {
        if vector["expand_refs"].is_u64() {
            continue;
        }
        let refusal = computer
            .call(vector["method"].as_str().unwrap(), &vector["params"])
            .unwrap_err();
        assert_eq!(
            refusal.code.as_str(),
            vector["code"].as_str().unwrap(),
            "{}",
            vector["name"]
        );
    }
    let replies = vector_file("replies.json");
    for vector in replies["replies"].as_array().unwrap() {
        if vector["method"] == "agent_data.describe" {
            serde_json::from_value::<cortexkit_role_agent_data::describe::DescribeReply>(
                vector["reply"].clone(),
            )
            .unwrap();
        }
    }
}

/// Writes one request and its reply in the daemon envelope (§3 of the
/// agent-data contract): `{"method","params"}` out, `{"result"}` back.
fn sample(directory: Option<&Path>, name: &str, method: &str, params: Value, reply: &Value) {
    let Some(directory) = directory else {
        return;
    };
    let body = json!({
        "request": {"method": method, "params": params},
        "response": {"result": reply},
    });
    let mut text = serde_json::to_string_pretty(&body).unwrap();
    text.push('\n');
    std::fs::write(directory.join(name), text).unwrap();
}

/// Runs the archive and restore wire exchange through the real participant.
/// With `AFT_AGENT_DATA_ARCHIVE_SAMPLES` set to a directory, it also writes
/// each exchange there as a sample other modules can pin.
#[test]
fn archive_and_restore_wire_samples() {
    let directory = std::env::var_os("AFT_AGENT_DATA_ARCHIVE_SAMPLES").map(PathBuf::from);
    if let Some(directory) = &directory {
        std::fs::create_dir_all(directory).unwrap();
    }
    let directory = directory.as_deref();
    let temp = tempfile::tempdir().unwrap();
    let door = MemoryDoor::aft();
    let source = Computer::new(temp.path(), "source", &door, true);
    let exchange = |name: &str, method: &str, params: Value| {
        let reply = source.call(method, &params).unwrap();
        sample(directory, name, method, params, &reply);
        reply
    };

    let describe = exchange("01-describe.json", "agent_data.describe", json!({}));
    assert_eq!(describe["archive"], true);
    for method in ["agent_data.prepare", "agent_data.export"] {
        source.call(method, &cut(ARCHIVE_CUT)).unwrap();
    }
    door.entorhinal_seal(ARCHIVE_CUT, SESSION_REF, 0);
    let released = exchange(
        "02-release-archive.json",
        "agent_data.release",
        archive_release(),
    );
    assert_eq!(released, json!({"enforced":false}));
    let diverged = exchange(
        "03-restore-diverged.json",
        "agent_data.diverged",
        cut(RESTORE_CUT),
    );
    assert_eq!(diverged, json!({"refs":[{"state":"at_cut"}]}));
    let imported = exchange(
        "04-restore-import.json",
        "agent_data.import",
        restore(RESTORE_CUT, ARCHIVE_CUT),
    );
    assert_eq!(imported["items"][0]["sessionRef"], SESSION_REF);
    let activated = exchange(
        "05-restore-activate.json",
        "agent_data.activate",
        restore(RESTORE_CUT, ARCHIVE_CUT),
    );
    assert_eq!(activated, json!({}));
    // The abort sample follows an import under a second restore cut, so the
    // restore being aborted has staged data to drop.
    source
        .call(
            "agent_data.import",
            &restore(SECOND_RESTORE_CUT, ARCHIVE_CUT),
        )
        .unwrap();
    let aborted = exchange(
        "06-restore-abort.json",
        "agent_data.abort",
        restore(SECOND_RESTORE_CUT, ARCHIVE_CUT),
    );
    assert_eq!(aborted, json!({}));
}

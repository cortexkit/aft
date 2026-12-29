use std::fs;
use std::path::{Path, PathBuf};

use aft_engine::checkpoint::CheckpointStore;
use cortexkit_project_identity::{EnumerateReply, ResolveReply};

use super::*;

mod history_policy;
use crate::agent_data::native::NativeStores;
use crate::agent_data::ProjectRegistry;
use crate::backup::{hash_session, BackupStore};
use crate::harness::Harness;

const SAMPLE_FOLDER: &str = "/projects/chat/subfolder";

#[derive(Debug)]
struct Registry {
    project: PathBuf,
    outside: PathBuf,
}

fn root_record(root: &Path) -> Value {
    json!({"root":root,"remotes":[],"identity":"bound", "incarnation":null,
        "registrationEpoch":null,"approval":{"state":"approved","journalSeq":null},
        "rootKey":{"kind":"label","rootKey":"checkout"}})
}

impl ProjectRegistry for Registry {
    fn resolve(&self, path: &Path) -> Result<ResolveReply, String> {
        let (id, root) = if path.starts_with(&self.project) {
            ("chat", &self.project)
        } else if path.starts_with(&self.outside) {
            ("other-project", &self.outside)
        } else {
            return Err("test path has no fixture project".into());
        };
        Ok(
            serde_json::from_value(json!({"projectId":id,"via":"root","gone":false,
            "generation":1,"incarnation":"fixture","canonicalRoot":root,
            "rootRecords":[root_record(root)]}))
            .unwrap(),
        )
    }

    fn enumerate(&self) -> Result<EnumerateReply, String> {
        let projects =
            [("chat", &self.project), ("other-project", &self.outside)].map(|(id, root)| {
                json!({"projectId":id, "name":id,"roots":[root],"implicit":false,"refKind":"local",
                "rootRecords":[root_record(root)]})
            });
        Ok(
            serde_json::from_value(json!({"workspaces":[],"projects":projects,
            "generation":1,"incarnation":"fixture"}))
            .unwrap(),
        )
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    storage: PathBuf,
    registry: Arc<Registry>,
    ctx: aft_engine::context::AppContext,
    user: crate::subc_config::ApprovedUser,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("chat");
        let outside = root.join("outside");
        fs::create_dir(&project).unwrap();
        fs::create_dir(project.join("subfolder")).unwrap();
        fs::create_dir(&outside).unwrap();
        let storage = root.join("storage");
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                ..Default::default()
            },
        );
        let user = crate::subc_config::ApprovedUser::new(crate::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "synthetic settings".into(),
            doc: "{}".into(),
        });
        crate::config_live::commit_daemon_history(&ctx, &user, false).unwrap();
        Self {
            _temp: temp,
            storage,
            registry: Arc::new(Registry { project, outside }),
            ctx,
            user,
        }
    }

    fn undo(&self, harness: Harness) -> BackupStore {
        let mut store = BackupStore::new_for_unit_test();
        store.set_storage_dir_for_harness(self.storage.clone(), harness);
        store.set_portable_registry(self.registry.clone());
        store
    }

    fn checkpoints(&self, harness: Harness) -> CheckpointStore {
        let mut store = CheckpointStore::for_storage(self.storage.clone());
        store.set_storage_dir_for_harness(self.storage.clone(), harness);
        store.set_portable_registry(self.registry.clone());
        store
    }

    fn edit(&self, harness: Harness, session: &str, path: &Path) {
        let mut store = self.undo(harness);
        fs::write(path, b"undo baseline").unwrap();
        assert!(store
            .snapshot_with_op(session, path, "edit", Some("edit-one"))
            .unwrap()
            .is_some());
        fs::write(path, b"current").unwrap();
        store.record_post_mutation_states();
    }

    fn target_checkpoint_path(&self) -> PathBuf {
        self.storage
            .join("runner/checkpoints")
            .join(hash_session("new-chat"))
            .join("save")
    }

    fn block_target_checkpoint(&self) -> PathBuf {
        // A file where the checkpoint directory should be blocks publication after undo.
        let blocker = self.target_checkpoint_path();
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        fs::write(&blocker, b"block publication").unwrap();
        blocker
    }

    fn send(&self, principal: Option<&Principal>, mut request: Value) -> Result<Value, ErrorBody> {
        if request["params"]["folder"] == SAMPLE_FOLDER {
            request["params"]["folder"] = json!(self.registry.project.join("subfolder"));
        }
        handle(principal, Some(request), || {
            let app = self.ctx.app();
            let storage = self.storage.clone();
            Ok(NativeStores::new(
                storage.clone(),
                self.registry.clone(),
                self.ctx.db(),
                app.history_boundary_for_transfer(&storage),
                move |from, to| app.admit_history_transfer(&storage, from, to),
            ))
        })
    }
}

fn prefrontal() -> Principal {
    Principal::Reserved {
        module_id: "prefrontal".into(),
    }
}

fn request(key: &str, from: &str, to: &str) -> Value {
    json!({"op":"agent_data.copy_session","params":{
        "request_key":key,"from":{"harness":from,"session":"old-chat"},
        "to":{"harness":to,"session":"new-chat"},"folder":SAMPLE_FOLDER
    }})
}

#[test]
fn copy_session_refusals_log_safe_messages_and_preserve_error_bodies() {
    let cases = [
        (
            Error::Invalid("A fixed reason."),
            "invalid_params",
            "A fixed reason.",
        ),
        (
            Error::Conflict,
            "request_key_conflict",
            "This request key was used for a different copy.",
        ),
        (
            Error::Busy,
            "busy",
            "Session history is busy; retry the copy.",
        ),
        (
            Error::AgentBoundary,
            "agent_boundary",
            "Cannot copy history across agent namespaces.",
        ),
        (
            Error::TargetNotEmpty,
            "target_not_empty",
            "The target session already has history.",
        ),
        (
            Error::Unavailable("store read failed".into()),
            "unavailable",
            "Session history could not be copied.",
        ),
    ];
    for (error, code, message) in cases {
        let (actual, logs) = crate::logging::capture_log_lines(|| refusal(error));
        assert_eq!(actual.code, code);
        assert_eq!(actual.message, message);
        let expected = match code {
            "busy" => Some(("chat_busy", "no")),
            "agent_boundary" => Some(("undo_history_of_another_fonso", "no")),
            "target_not_empty" => Some(("undo_history_exists", "no")),
            "unavailable" => Some(("undo_history_unconfirmed", "unknown")),
            _ => None,
        };
        if let Some((code, started)) = expected {
            let detail = actual.detail.unwrap();
            assert_eq!(detail["causes"][0]["code"], code);
            assert_eq!(detail["causes"][0]["started"], started);
        } else {
            assert!(actual.detail.is_none());
        }
        let line = logs
            .iter()
            .find(|line| line.contains("agent_data.copy_session:"))
            .unwrap();
        assert!(line.contains(&format!("{code}: {message}")), "{line}");
        if code == "unavailable" {
            assert!(line.contains("store read failed"), "{line}");
        }
    }

    let (denied, logs) = crate::logging::capture_log_lines(|| {
        handle(Some(&Principal::Direct), None, || {
            panic!("must not open stores")
        })
    });
    let denied = denied.unwrap_err();
    assert_eq!(denied.code, "not_allowed");
    assert_eq!(denied.message, "Only prefrontal may copy session history.");
    assert!(denied.detail.is_none());
    assert!(logs.iter().any(|line| line.contains(
        "agent_data.copy_session: not_allowed: Only prefrontal may copy session history."
    )));

    let mut invalid = request("private-key", "pi", "pi");
    invalid["params"]["folder"] = json!(42);
    let (error, logs) = crate::logging::capture_log_lines(|| {
        handle(Some(&prefrontal()), Some(invalid), || {
            panic!("must not open stores")
        })
    });
    let error = error.unwrap_err();
    assert_eq!(
        serde_json::to_value(error).unwrap(),
        serde_json::to_value(ErrorBody::new(
            "invalid_params",
            "Expected request_key, from, to, and folder."
        ))
        .unwrap()
    );
    assert!(logs.iter().any(|line| line.contains("agent_data.copy_session: invalid_params: Expected request_key, from, to, and folder. (decode: invalid type)")));

    let mut invalid = request("private-key", "pi", "pi");
    invalid["params"]["private-field-name"] = json!("private-value");
    let (error, logs) = crate::logging::capture_log_lines(|| {
        handle(Some(&prefrontal()), Some(invalid), || {
            panic!("must not open stores")
        })
    });
    let error = error.unwrap_err();
    assert_eq!(
        serde_json::to_value(error).unwrap(),
        serde_json::to_value(ErrorBody::new(
            "invalid_params",
            "Expected request_key, from, to, and folder."
        ))
        .unwrap()
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("decode: unknown field `private-field-name`")),
        "{logs:?}"
    );
    assert!(
        logs.iter().all(|line| !line.contains("private-value")),
        "{logs:?}"
    );
}

#[test]
fn copy_session_decode_categories_include_names_without_values() {
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Named {
        #[allow(dead_code)]
        field: String,
    }
    #[derive(Debug, serde::Deserialize)]
    enum Choice {
        Known,
    }

    for (input, expected) in [
        (r#"{"field":"x","extra":"secret"}"#, "unknown field `extra`"),
        (r#"{}"#, "missing field `field`"),
        (
            r#"{"field":"x","field":"secret"}"#,
            "duplicate field `field`",
        ),
    ] {
        let error = serde_json::from_str::<Named>(input).unwrap_err();
        assert_eq!(decode_category(&error), expected);
    }
    let error = serde_json::from_str::<Choice>(r#""Other""#).unwrap_err();
    assert_eq!(decode_category(&error), "unknown variant `Other`");
}

fn session_bytes(root: &Path, harness: &str, session: &str) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("{}: {error}", dir.display()),
        };
        for item in entries {
            let item = item.unwrap();
            if item.file_type().unwrap().is_dir() {
                collect(&item.path(), out);
            } else {
                out.push((item.path(), fs::read(item.path()).unwrap()));
            }
        }
    }
    let mut bytes = Vec::new();
    for domain in ["backups", "checkpoints"] {
        collect(
            &root.join(harness).join(domain).join(hash_session(session)),
            &mut bytes,
        );
    }
    bytes.sort();
    bytes
}

#[test]
fn copy_session_restores_undo_and_checkpoints_without_touching_source() {
    for (from, source, to, target) in [
        ("opencode", Harness::Opencode, "opencode2", Harness::Runner),
        ("pi", Harness::Pi, "pi", Harness::Pi),
        ("pi", Harness::Pi, "broca", Harness::Runner),
    ] {
        let f = Fixture::new();
        let file = f.registry.project.join("edit.txt");
        fs::write(&file, b"checkpoint baseline").unwrap();
        f.checkpoints(source.clone())
            .create_for_files("old-chat", "save", vec![file.clone()])
            .unwrap();
        f.edit(source.clone(), "old-chat", &file);
        let original = session_bytes(&f.storage, &source.storage_segment(), "old-chat");
        let reply = f
            .send(Some(&prefrontal()), request("copy", from, to))
            .unwrap();
        assert_eq!(
            reply,
            json!({"done":{"undo_files":1,"undo_entries":1,"checkpoints":1,"dropped":{},"already_done":false}})
        );
        assert_eq!(
            fs::read(&file).unwrap(),
            b"current",
            "copy must not edit the project"
        );
        f.undo(target.clone())
            .restore_latest("new-chat", &file)
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"undo baseline");
        fs::write(&file, b"current").unwrap();
        f.checkpoints(target).restore("new-chat", "save").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"checkpoint baseline");
        assert_eq!(
            session_bytes(&f.storage, &source.storage_segment(), "old-chat"),
            original
        );
    }
}

fn vector(name: &str, request: Value, result: Result<Value, ErrorBody>) {
    let reply = result.unwrap_or_else(|error| serde_json::to_value(error).unwrap());
    let actual = json!({"request":request,"reply":reply});
    let dir =
        Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/aft-copy-session-v1.1");
    let path = dir.join(format!("{name}.json"));
    if std::env::var_os("AFT_UPDATE_COPY_SESSION_VECTORS").as_deref() == Some("1".as_ref()) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .unwrap();
    } else {
        let expected: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(actual, expected, "copy session vector {name}");
    }
}

#[test]
fn copy_session_wire_vectors() {
    let principal = prefrontal();
    let f = Fixture::new();
    let inside = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &inside);
    let original = request("copy", "pi", "broca");
    let send = |name, req: Value| vector(name, req.clone(), f.send(Some(&principal), req));
    send("done", original.clone());
    send("already-done", original.clone());
    send("request-key-conflict", request("copy", "pi", "pi"));
    send("target-not-empty", request("other-key", "pi", "broca"));
    let mut invalid = request("invalid", "pi", "broca");
    invalid["params"]["folder"] = json!("relative/path");
    send("invalid-params", invalid);
    vector(
        "not-allowed",
        original.clone(),
        handle(Some(&Principal::Direct), Some(original), || {
            panic!("a non-prefrontal caller must not open storage or the project registry")
        }),
    );

    let empty = Fixture::new();
    let req = request("empty", "pi", "pi");
    vector(
        "nothing-to-copy",
        req.clone(),
        empty.send(Some(&principal), req),
    );

    let drops = Fixture::new();
    drops.edit(
        Harness::Pi,
        "old-chat",
        &drops.registry.project.join("inside.txt"),
    );
    let outside = drops.registry.outside.join("outside.txt");
    // Separate operations let the in-project edit survive the outside edit.
    fs::write(&outside, b"original").unwrap();
    let mut undo = drops.undo(Harness::Pi);
    assert!(undo
        .snapshot_with_op("old-chat", &outside, "edit", Some("outside-edit"))
        .unwrap()
        .is_some());
    fs::write(&outside, b"edited").unwrap();
    undo.record_post_mutation_states();
    let req = request("drop", "pi", "pi");
    vector(
        "done-with-drops",
        req.clone(),
        drops.send(Some(&principal), req),
    );
}

#[test]
fn copy_session_refuses_a_held_checkpoint_store_and_retries() {
    let f = Fixture::new();
    let store = f.checkpoints(Harness::Pi);
    let lock =
        crate::fs_lock::try_acquire(store.lock_path_for_test(), std::time::Duration::ZERO).unwrap();
    let req = request("held", "pi", "pi");
    let response = f.send(Some(&prefrontal()), req.clone()).unwrap_err();
    assert_eq!(response.code, "busy");
    drop(lock);
    assert!(f.send(Some(&prefrontal()), req).is_ok());
}

#[test]
fn copy_session_refuses_an_undo_stack_lease_on_either_side() {
    for session in ["old-chat", "new-chat"] {
        let f = Fixture::new();
        f.edit(Harness::Pi, session, &f.registry.project.join("inside.txt"));
        let dir = f.storage.join("pi/backups").join(hash_session(session));
        let stack = fs::read_dir(&dir)
            .unwrap()
            .map(Result::unwrap)
            .find(|item| item.path().join("meta.json").is_file())
            .unwrap();
        let lease = dir
            .join(".locks")
            .join(stack.file_name())
            .with_extension("lock");
        let held = crate::fs_lock::try_acquire(&lease, std::time::Duration::ZERO).unwrap();
        let req = request("held", "pi", "pi");
        assert_eq!(
            f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
            "busy"
        );
        drop(held);
        if session == "old-chat" {
            assert!(f.send(Some(&prefrontal()), req).is_ok());
        } else {
            assert_eq!(
                f.send(Some(&prefrontal()), req).unwrap_err().code,
                "target_not_empty"
            );
        }
    }
}

#[test]
fn copy_session_preserves_deep_undo_history_with_or_without_retry() {
    const ENTRIES: usize = 25;
    for interrupted in [false, true] {
        let f = Fixture::new();
        let file = f.registry.project.join("inside.txt");
        let mut source = f.undo(Harness::Pi);
        source.set_policy(crate::backup::BackupPolicy {
            max_depth: 30,
            ..source.policy()
        });
        fs::write(&file, "0").unwrap();
        for edit in 0..ENTRIES {
            assert!(source
                .snapshot_with_op("old-chat", &file, "edit", Some(&format!("edit-{edit}")))
                .unwrap()
                .is_some());
            fs::write(&file, (edit + 1).to_string()).unwrap();
            source.record_post_mutation_states();
        }
        assert_eq!(source.disk_history_count("old-chat", &file), ENTRIES);
        f.checkpoints(Harness::Pi)
            .create_for_files("old-chat", "save", vec![file.clone()])
            .unwrap();

        let mut target = f.undo(Harness::Runner);
        let target_depth = target.policy().max_depth;
        assert!(target_depth < ENTRIES);
        let req = request("deep", "pi", "broca");
        if interrupted {
            let blocker = f.block_target_checkpoint();
            assert_eq!(
                f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
                "unavailable"
            );
            assert_eq!(target.disk_history_count("new-chat", &file), ENTRIES);
            fs::remove_file(blocker).unwrap();
        }

        assert_eq!(
            f.send(Some(&prefrontal()), req.clone()).unwrap(),
            json!({"done":{"undo_files":1,"undo_entries":ENTRIES,"checkpoints":1,"dropped":{},"already_done":false}})
        );
        assert_eq!(
            f.send(Some(&prefrontal()), req).unwrap()["done"]["already_done"],
            true
        );
        let history = target.try_history("new-chat", &file).unwrap();
        assert_eq!(history.len(), ENTRIES);
        for (edit, entry) in history.iter().enumerate() {
            assert_eq!(entry.content().unwrap(), edit.to_string());
        }

        assert!(target
            .snapshot("new-chat", &file, "next edit")
            .unwrap()
            .is_some());
        target.record_post_mutation_states();
        assert_eq!(target.disk_history_count("new-chat", &file), target_depth);
        assert_eq!(source.disk_history_count("old-chat", &file), ENTRIES);
    }
}

#[test]
fn copy_session_pending_retry_finishes_interrupted_publication() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    let req = request("pending", "pi", "broca");
    let blocker = f.block_target_checkpoint();
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    fs::remove_file(&blocker).unwrap();
    fs::create_dir(&blocker).unwrap(); // An interrupted record with no published metadata.
    assert_eq!(
        f.send(Some(&prefrontal()), request("pending", "pi", "pi"))
            .unwrap_err()
            .code,
        "request_key_conflict"
    );
    fs::write(&file, b"changed after interruption").unwrap();
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap(),
        json!({"done":{"undo_files":1,"undo_entries":1,"checkpoints":1,"dropped":{},"already_done":false}})
    );
    assert!(blocker.join("meta.json").is_file());
    assert_eq!(
        f.send(Some(&prefrontal()), req).unwrap()["done"]["already_done"],
        true
    );
    assert!(f
        .checkpoints(Harness::Runner)
        .restore("new-chat", "save")
        .is_err());
    assert_eq!(fs::read(&file).unwrap(), b"changed after interruption");
    fs::write(&file, b"current").unwrap();
    f.checkpoints(Harness::Runner)
        .restore("new-chat", "save")
        .unwrap();
    f.undo(Harness::Runner)
        .restore_latest("new-chat", &file)
        .unwrap();
    assert_eq!(fs::read(file).unwrap(), b"undo baseline");
}

#[test]
#[cfg(unix)]
fn copy_session_pending_retry_repairs_missing_undo_post_state() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    let req = request("pending", "pi", "broca");

    // The undo metadata has been renamed when the backup sync group finishes,
    // but the post-state annotation and the checkpoint have not been written.
    aft_base::durability::FAIL_GROUP_SYNC.with(|fail| fail.set(true));
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    let target = f
        .storage
        .join("runner/backups")
        .join(hash_session("new-chat"));
    let stack = fs::read_dir(target)
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| path.join("meta.json").is_file())
        .expect("the interrupted copy published undo metadata");
    let post_state = stack.join("post-state.json");
    assert!(!post_state.exists());

    // A present sidecar with an absent row or a conflicting postimage is not
    // the same as a copy that stopped before publishing a sidecar at all.
    let meta: Value = serde_json::from_slice(&fs::read(stack.join("meta.json")).unwrap()).unwrap();
    let id = meta["entries"][0]["backup_id"].as_str().unwrap();
    for annotation in [json!({}), json!({ (id): "absent" })] {
        let bytes = serde_json::to_vec(&annotation).unwrap();
        fs::write(&post_state, &bytes).unwrap();
        assert_eq!(
            f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
            "target_not_empty"
        );
        assert_eq!(fs::read(&post_state).unwrap(), bytes);
    }
    fs::remove_file(&post_state).unwrap();

    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap(),
        json!({"done":{"undo_files":1,"undo_entries":1,"checkpoints":1,"dropped":{},"already_done":false}})
    );
    assert!(post_state.is_file());
    assert_eq!(
        f.send(Some(&prefrontal()), req).unwrap()["done"]["already_done"],
        true
    );
    f.undo(Harness::Runner)
        .restore_latest("new-chat", &file)
        .unwrap();
    assert_eq!(fs::read(file).unwrap(), b"undo baseline");
}

#[test]
#[cfg(unix)]
fn copy_session_pending_retry_does_not_replace_published_checkpoint_blobs() {
    use aft_base::durability::{self, EventKind};

    let f = Fixture::new();
    let first = f.registry.project.join("first.txt");
    let second = f.registry.project.join("second.txt");
    fs::write(&first, b"first checkpoint file").unwrap();
    fs::write(&second, b"second checkpoint file").unwrap();
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![first, second])
        .unwrap();
    let checkpoint = f.target_checkpoint_path();
    let req = request("pending", "pi", "broca");

    durability::FAIL_DIRECTORY_SYNC.with(|fail| fail.replace(Some(checkpoint.clone())));
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    assert!(checkpoint.join("meta.json").is_file());
    durability::take();

    assert_eq!(
        f.send(Some(&prefrontal()), req).unwrap(),
        json!({"done":{"undo_files":0,"undo_entries":0,"checkpoints":1,"dropped":{},"already_done":false}})
    );
    let events = durability::take();
    assert!(events.contains(&(EventKind::DirectorySync, checkpoint.clone())));
    assert!(!events.iter().any(|(kind, path)| {
        *kind == EventKind::AtomicReplace && path.starts_with(&checkpoint)
    }));
}

#[test]
fn copy_session_pending_retry_preserves_newer_same_name_checkpoint() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    fs::write(&file, b"source checkpoint").unwrap();
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    f.edit(Harness::Pi, "old-chat", &file);

    let blocker = f.block_target_checkpoint();
    let req = request("pending", "pi", "broca");
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    assert!(session_bytes(&f.storage, "runner", "new-chat")
        .iter()
        .any(
            |(path, bytes)| path.starts_with(f.storage.join("runner/backups"))
                && bytes == b"undo baseline"
        ));
    fs::remove_file(blocker).unwrap();

    fs::write(&file, b"newer checkpoint").unwrap();
    f.checkpoints(Harness::Runner)
        .create_for_files("new-chat", "save", vec![file.clone()])
        .unwrap();
    // The source undo still projects only when its recorded postimage matches.
    fs::write(&file, b"current").unwrap();
    let retry = f.send(Some(&prefrontal()), req);
    f.checkpoints(Harness::Runner)
        .restore("new-chat", "save")
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"newer checkpoint");
    assert_eq!(retry.unwrap_err().code, "target_not_empty");
}

#[test]
fn copy_session_pending_retry_preserves_newer_undo_in_same_operation_and_path() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    let blocker = f.block_target_checkpoint();
    let req = request("pending", "pi", "broca");
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    fs::remove_file(blocker).unwrap();

    let mut undo = f.undo(Harness::Runner);
    fs::write(&file, b"newer undo baseline").unwrap();
    assert!(undo
        .snapshot_with_op("new-chat", &file, "edit", Some("edit-one"))
        .unwrap()
        .is_some());
    // Keep the source postimage applicable; the operation id and path alone
    // would authorize replacing this newer entry with the source stack.
    fs::write(&file, b"current").unwrap();
    undo.record_post_mutation_states();
    let retry = f.send(Some(&prefrontal()), req);
    f.undo(Harness::Runner)
        .restore_latest("new-chat", &file)
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"newer undo baseline");
    assert_eq!(retry.unwrap_err().code, "target_not_empty");
}

#[test]
fn copy_session_pending_retry_refuses_a_changed_source_checkpoint() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    let blocker = f.block_target_checkpoint();
    let req = request("pending", "pi", "broca");
    assert_eq!(
        f.send(Some(&prefrontal()), req.clone()).unwrap_err().code,
        "unavailable"
    );
    fs::remove_file(&blocker).unwrap();

    fs::write(&file, b"different source checkpoint").unwrap();
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "save", vec![file.clone()])
        .unwrap();
    fs::write(&file, b"current").unwrap();
    assert_eq!(
        f.send(Some(&prefrontal()), req).unwrap_err().code,
        "target_not_empty"
    );
    assert!(!blocker.exists());
    f.undo(Harness::Runner)
        .restore_latest("new-chat", &file)
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"undo baseline");
}

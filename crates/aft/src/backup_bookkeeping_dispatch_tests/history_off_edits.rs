use super::{dispatch, fixture, request, AppContext};
use aft::backup::BackupStore;
use aft::db::{backups, DbMutex};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SESSION: &str = "backup-bookkeeping";

// Capture bytes and directory membership under history roots only. In
// particular, the DB is observed via SQLite, never via an extra file handle.
fn disk_history(storage: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(
        root: &Path,
        path: &Path,
        in_history: bool,
        saved: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                let in_history = in_history
                    || matches!(
                        entry.file_name().to_str(),
                        Some("backups" | "checkpoints" | "automatic-checkpoints")
                    );
                if in_history {
                    saved.insert(path.strip_prefix(root).unwrap().to_path_buf(), None);
                }
                visit(root, &path, in_history, saved);
            } else if in_history && kind.is_file() {
                assert!(!aft::db::file_identity::is_live_sqlite_file(&path));
                saved.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    Some(fs::read(path).unwrap()),
                );
            }
        }
    }
    let mut saved = BTreeMap::new();
    visit(storage, storage, false, &mut saved);
    saved
}

fn db_history(db: &DbMutex) -> Vec<backups::BackupRow> {
    let conn = db.lock().unwrap();
    backups::list_backup_stacks(&conn, None, None)
        .unwrap()
        .into_iter()
        .flat_map(|stack| {
            backups::list_backups(&conn, &stack.harness, &stack.session_id, &stack.path_hash)
                .unwrap()
        })
        .collect()
}

fn hashline(ctx: &AppContext, path: &str, body: &str) -> aft::protocol::RawRequest {
    let read = dispatch(
        request("read", json!({"file":path,"_hashline_requested_path":path})),
        ctx,
    );
    let tag = read.data["hashline_tag"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a tag for {path}: {read:?}"));
    request(
        "hashline_edit",
        json!({"patch":format!(
            "*** Begin Patch\n[{path}#{tag}]\n{body}\n*** End Patch"
        )}),
    )
}

#[test]
fn history_off_mutations_leave_seeded_disk_and_db_history_untouched() {
    let (root, ctx) = fixture();
    let root = root.path().canonicalize().unwrap();
    let storage = ctx.storage_dir();
    let db = Arc::new(DbMutex::new(
        aft::db::open(&storage.join("aft.db")).unwrap(),
    ));
    {
        let store = ctx.backup().lock();
        store.set_db_pool(db.clone());
        store.set_db_harness(aft_base::harness::Harness::Pi);
        store.set_db_project_key("off-edit-fixture".into());
    }
    let user = root.join("user.jsonc");
    let set_history = |doc| {
        fs::write(&user, doc).unwrap();
        aft::config_live::reload_file_history(&ctx, Some(user.clone()));
    };
    set_history("{}");
    for (name, text) in [
        ("seed.txt", "original\n"),
        ("other.txt", "other\n"),
        ("hash.txt", "hash\n"),
        ("Lower.txt", "case\n"),
        (
            "named.ts",
            "export function keep() { return 1; }\nexport function moveMe() { return 2; }\n",
        ),
    ] {
        fs::write(root.join(name), text).unwrap();
    }
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/a.txt"), "nested\n").unwrap();
    let seed = dispatch(
        request("checkpoint", json!({"files":["seed.txt"],"name":"seed"})),
        &ctx,
    );
    assert!(seed.success, "{seed:?}");
    let seed = dispatch(
        request("write", json!({"file":"seed.txt","content":"seeded\n"})),
        &ctx,
    );
    assert!(
        seed.success && seed.data["backup_id"].is_string(),
        "{seed:?}"
    );
    assert_eq!(
        ctx.backup()
            .lock()
            .try_history(SESSION, &root.join("seed.txt"))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(ctx.checkpoint().lock().list(SESSION).unwrap().len(), 1);
    set_history(r#"{"backup":{"enabled":false}}"#);

    let before_disk = disk_history(&storage);
    let before_db = db_history(&db);
    assert_eq!(
        before_db.len(),
        1,
        "the seeded step must have a restorable mirror row"
    );
    assert!(before_disk.keys().any(|path| path.ends_with("meta.json")));
    assert!(before_disk
        .keys()
        .any(|path| path.starts_with("unbound/checkpoints")));

    let binding = ctx.hashline_bindings().register(
        &root,
        SESSION.to_string(),
        aft::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(binding.effective);
    let check = |req| {
        let result = dispatch(req, &ctx);
        assert!(result.success, "{result:?}");
        assert_eq!(
            result.data["backup_skipped_reason"], "disabled",
            "{result:?}"
        );
        assert_ne!(result.data["complete"], false, "{result:?}");
        assert_eq!(disk_history(&storage), before_disk, "{result:?}");
        assert_eq!(db_history(&db), before_db, "{result:?}");
        result
    };

    check(request(
        "edit_match",
        json!({"file":"seed.txt","match":"seeded","replacement":"edited"}),
    ));
    check(request(
        "write",
        json!({"file":"new.txt","content":"new\n"}),
    ));
    check(request(
        "apply_patch",
        json!({"patch_text":"*** Begin Patch\n*** Update File: other.txt\n@@\n-other\n+patch\n*** End Patch"}),
    ));
    check(request(
        "edit_match",
        json!({"file":"*.txt","match":"patch","replacement":"glob"}),
    ));
    check(request(
        "delete_file",
        json!({"file":"tree","recursive":true}),
    ));
    assert!(!root.join("tree").exists());
    check(request(
        "move_file",
        json!({"file":"new.txt","destination":"renamed.txt"}),
    ));
    assert_eq!(
        fs::read_to_string(root.join("renamed.txt")).unwrap(),
        "new\n"
    );
    assert!(!root.join("new.txt").exists());
    let moved = check(request(
        "move_symbol",
        json!({"file":"named.ts","symbol":"moveMe","destination":"symbol.ts","format":false}),
    ));
    assert!(moved.data.get("checkpoint_name").is_none());
    assert!(fs::read_to_string(root.join("symbol.ts"))
        .unwrap()
        .contains("moveMe"));
    check(hashline(&ctx, "hash.txt", "PUT 1:\n+hashed"));
    assert_eq!(
        fs::read_to_string(root.join("hash.txt")).unwrap(),
        "hashed\n"
    );
    if root.join("lower.txt").exists() {
        let moved = check(hashline(&ctx, "Lower.txt", "MV lower.txt"));
        let names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            names.iter().any(|name| name == "lower.txt"),
            "{names:?} after {moved:?}"
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("seed.txt")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("other.txt")).unwrap(),
        "glob\n"
    );

    // A cold reader using the committed generation and the resident store both
    // see no undo sequence after re-enable, while the named checkpoint stays.
    set_history("{}");
    let mut cold = BackupStore::new();
    cold.set_storage_dir(storage.clone());
    let admission = ctx.admit_local_history(ctx.config().harness.as_ref());
    aft::backup::boundary::with_history_admission(admission, || {
        assert!(ctx
            .backup()
            .lock()
            .try_tracked_files(SESSION)
            .unwrap()
            .is_empty());
        assert!(cold.try_tracked_files(SESSION).unwrap().is_empty());
        assert_eq!(ctx.checkpoint().lock().list(SESSION).unwrap().len(), 1);
    });
}

#[test]
fn history_off_preserves_mutation_storage_refusals() {
    let (_root, ctx) = fixture();
    let storage = ctx.storage_dir();
    let blocked = storage.join("protected.txt");
    fs::write(&blocked, "original\n").unwrap();
    let calls = [
        ("write", json!({"file":blocked,"content":"changed\n"})),
        ("delete_file", json!({"file":blocked})),
        (
            "move_file",
            json!({"file":blocked,"destination":"moved.txt"}),
        ),
        (
            "apply_patch",
            json!({"patch_text":format!(
                "*** Begin Patch\n*** Update File: {}\n@@\n-original\n+changed\n*** End Patch",
                blocked.display()
            )}),
        ),
    ];
    let run = || {
        calls
            .iter()
            .map(|(command, params)| {
                let response = dispatch(request(command, params.clone()), &ctx);
                assert!(!response.success, "{response:?}");
                assert_eq!(response.data["code"], "denied_floor", "{response:?}");
                assert_eq!(fs::read_to_string(&blocked).unwrap(), "original\n");
                response.data
            })
            .collect::<Vec<_>>()
    };
    let on = run();
    let user = ctx
        .config()
        .project_root
        .as_ref()
        .unwrap()
        .join("user.jsonc");
    fs::write(&user, r#"{"backup":{"enabled":false}}"#).unwrap();
    aft::config_live::reload_file_history(&ctx, Some(user));
    assert_eq!(run(), on);
}

/// The permission check of a whole call looks the new name up before the
/// rename, and on Windows it finds the file under its old one.
#[test]
fn a_hashline_change_of_case_keeps_the_new_name_until_undo() {
    let (root, ctx) = fixture();
    let root = root.path().canonicalize().unwrap();
    fs::write(root.join("Lower.txt"), "case\n").unwrap();
    if !root.join("lower.txt").exists() {
        return;
    }
    let binding = ctx.hashline_bindings().register(
        &root,
        SESSION.to_string(),
        aft::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(binding.effective);
    let names = || -> Vec<_> {
        fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.eq_ignore_ascii_case("lower.txt"))
            .collect()
    };
    let edit = hashline(&ctx, "Lower.txt", "PUT 1:\n+changed\nMV lower.txt");
    let moved = dispatch(edit, &ctx);
    assert!(moved.success, "{moved:?}");
    assert_eq!(names(), ["lower.txt"], "{moved:?}");
    assert_eq!(
        fs::read_to_string(root.join("lower.txt")).unwrap(),
        "changed\n"
    );
    let undone = dispatch(request("undo", json!({})), &ctx);
    assert!(undone.success, "{undone:?}");
    assert_eq!(names(), ["Lower.txt"], "{undone:?}");
    assert_eq!(
        fs::read_to_string(root.join("Lower.txt")).unwrap(),
        "case\n"
    );
}

/// Turning local history off keeps the earlier copies, so a person must still
/// be able to remove them then.
#[test]
fn purge_removes_earlier_copies_while_history_is_off() {
    let (root, ctx) = fixture();
    let root = root.path().canonicalize().unwrap();
    let storage = ctx.storage_dir();
    let db = Arc::new(DbMutex::new(
        aft::db::open(&storage.join("aft.db")).unwrap(),
    ));
    {
        let store = ctx.backup().lock();
        store.set_db_pool(db.clone());
        store.set_db_harness(aft_base::harness::Harness::Pi);
        store.set_db_project_key("off-purge-fixture".into());
    }
    let user = root.join("user.jsonc");
    fs::write(&user, "{}").unwrap();
    aft::config_live::reload_file_history(&ctx, Some(user.clone()));
    let run = |command, params| {
        let response = dispatch(request(command, params), &ctx);
        assert!(response.success, "{command}: {response:?}");
        response.data
    };
    for (name, text) in [("secret.txt", "old secret\n"), ("kept.txt", "old kept\n")] {
        fs::write(root.join(name), text).unwrap();
    }
    run(
        "checkpoint",
        json!({"files":["secret.txt", "kept.txt"],"name":"both"}),
    );
    for name in ["secret.txt", "kept.txt"] {
        run("write", json!({"file":name,"content":"new\n"}));
    }
    let copies_of = |text: &str| {
        disk_history(&storage)
            .into_values()
            .flatten()
            .filter(|bytes| bytes == text.as_bytes())
            .count()
    };
    assert_eq!((copies_of("old secret\n"), db_history(&db).len()), (2, 2));

    fs::write(&user, r#"{"backup":{"enabled":false}}"#).unwrap();
    aft::config_live::reload_file_history(&ctx, Some(user));
    let refused = dispatch(request("list_checkpoints", json!({})), &ctx);
    assert_eq!(refused.data["code"], "backups_disabled", "{refused:?}");

    run("safety_purge_paths", json!({"file":"secret.txt"}));
    let purged = run("safety_purge", json!({"file":"secret.txt"}));
    assert_eq!(purged["complete"], true, "{purged}");
    assert_eq!(
        purged["undo_paths_removed"].as_array().unwrap().len(),
        1,
        "{purged}"
    );
    assert_eq!(purged["checkpoints_pruned"][0]["name"], "both", "{purged}");
    assert_eq!((copies_of("old secret\n"), db_history(&db).len()), (0, 1));
    assert_eq!(copies_of("old kept\n"), 2);
}

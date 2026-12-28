use crate::config::Config;
use crate::context::AppContext;
use crate::edit::mutation::set_before_last_look;
use crate::executor::Lane;
use crate::parser::TreeSitterProvider;
use crate::path_identity::ProjectRootId;
use crate::protocol::RawRequest;
use crate::protocol::Response;
use aft_base::executor::tests::stale_write::*;
use aft_engine::test_bridge::search_misc::executor_test_support::test_executor;
use aft_engine::test_bridge::search_misc::set_before_check;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn run(req: &RawRequest, ctx: &AppContext) -> Response {
    use crate::commands::*;
    match req.command.as_str() {
        "edit_match" => edit_match::handle_edit_match(req, ctx),
        "edit_symbol" => edit_symbol::handle_edit_symbol(req, ctx),
        "write" => write::handle_write(req, ctx),
        "batch" => batch::handle_batch(req, ctx),
        "apply_patch" => apply_patch::handle_apply_patch(req, ctx),
        "ast_replace" => ast_replace::handle_ast_replace(req, ctx),
        _ => panic!("unexpected test command"),
    }
}

fn context(root: &Path) -> Arc<AppContext> {
    Arc::new(crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            format_on_edit: false,
            ..Config::default()
        },
    ))
}

struct Hook(std::path::PathBuf);
impl Drop for Hook {
    fn drop(&mut self) {
        set_before_check(&self.0, None);
    }
}

fn race(tool: Tool) {
    race_paths(tool, false);
}

fn race_paths(tool: Tool, hard_link: bool) {
    let dir = tempfile::tempdir().unwrap();
    let outer = std::fs::canonicalize(dir.path()).unwrap();
    let inner = outer.join("nested");
    std::fs::create_dir(&inner).unwrap();
    let path = inner.join("shared.ts");
    std::fs::write(&path, ORIGINAL).unwrap();
    let other_path = if hard_link {
        let alias = inner.join("alias.ts");
        std::fs::hard_link(&path, &alias).unwrap();
        alias
    } else {
        path.clone()
    };
    let contexts = [context(&outer), context(&inner)];
    let roots = [
        ProjectRootId::from_path(&outer).unwrap(),
        ProjectRootId::from_path(&inner).unwrap(),
    ];
    let executor = test_executor(4, 2, 3, 2);
    for index in 0..2 {
        executor.register_actor(roots[index].clone(), Arc::clone(&contexts[index]));
    }
    let (arrived, arrival) = crossbeam_channel::bounded(2);
    let (release, released) = crossbeam_channel::bounded(2);
    let checks = AtomicUsize::new(0);
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if checks.fetch_add(1, Ordering::SeqCst) < 2 {
            arrived.send(()).unwrap();
            released
                .recv_timeout(Duration::from_secs(30))
                .expect("release both observed writers");
        }
    });
    set_before_check(&path, Some(Arc::clone(&hook)));
    set_before_check(&other_path, Some(hook));
    let _hook = Hook(path.clone());
    let _other_hook = Hook(other_path.clone());
    let handles: Vec<_> = roots
        .into_iter()
        .enumerate()
        .map(|(index, root)| {
            let req = request(
                tool,
                if index == 0 { &path } else { &other_path },
                index + 2,
            );
            executor.submit(
                root,
                Lane::Mutating,
                req.id.clone(),
                Box::new(move |ctx| run(&req, ctx)),
            )
        })
        .collect();
    for _ in 0..2 {
        arrival
            .recv_timeout(Duration::from_secs(30))
            .expect("both roots read the original");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ORIGINAL);
    release.send(()).unwrap();
    release.send(()).unwrap();
    let replies: Vec<_> = handles
        .into_iter()
        .map(|handle| {
            handle
                .recv_timeout(Duration::from_secs(20))
                .expect("writer completes without deadlock")
        })
        .collect();
    assert_eq!(
        replies.iter().filter(|reply| reply.success).count(),
        1,
        "{tool:?}: {replies:?}"
    );
    for (index, reply) in replies.iter().enumerate() {
        let session = format!("session-{}", index + 2);
        let history = contexts[index]
            .backup()
            .lock()
            .try_history(&session, if index == 0 { &path } else { &other_path })
            .unwrap();
        if reply.success {
            assert_winner(tool, &path, index + 2);
            assert_eq!(history.len(), 1, "winner has its normal undo snapshot");
            assert_eq!(history[0].content().unwrap(), ORIGINAL);
        } else {
            assert_eq!(reply.data["code"], "file_changed_since_read", "{reply:?}");
            assert!(
                history.is_empty(),
                "refused writer must have no undo snapshot"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn stale_write_hard_link_aliases_share_admission() {
    race_paths(Tool::Edit, true);
}

#[test]
fn stale_write_edit_two_roots() {
    race(Tool::Edit);
}
#[test]
fn stale_write_write_two_roots() {
    race(Tool::Write);
}
#[test]
fn stale_write_batch_two_roots() {
    race(Tool::Batch);
}
#[test]
fn stale_write_patch_two_roots() {
    race(Tool::Patch);
}

#[test]
fn stale_write_hashline_move_waits_for_both_paths() {
    use crate::edit::mutation::lock_files;
    use crate::hashline::integration::RegistrationRequest;

    for hold_destination in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let source = root.join("source.ts");
        let dest = root.join("dest.ts");
        std::fs::write(&source, ORIGINAL).unwrap();
        let ctx = context(&root);
        let session = "hashline-writer";
        let registration = ctx.hashline_bindings().register(
            &root,
            session,
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        assert!(registration.effective);
        let read: RawRequest = serde_json::from_value(json!({
            "id": "tag-source", "command": "read", "session_id": session,
            "file": source, "_hashline_requested_path": "source.ts"
        }))
        .unwrap();
        let read = crate::commands::read::handle_read(&read, &ctx);
        let tag = read.data["hashline_tag"].as_str().expect("tagged read");
        let req: RawRequest = serde_json::from_value(json!({
            "id": "move-source", "command": "hashline_edit", "session_id": session,
            "patch": format!("[source.ts#{tag}]\nMV dest.ts")
        }))
        .unwrap();

        let executor = test_executor(4, 2, 3, 2);
        let root_id = ProjectRootId::from_path(&root).unwrap();
        executor.register_actor(root_id.clone(), ctx);
        let held = if hold_destination { &dest } else { &source };
        let admission = lock_files(&[held]);
        let (arrived, arrival) = crossbeam_channel::bounded(1);
        set_before_check(held, Some(Arc::new(move || arrived.send(()).unwrap())));
        let _hook = Hook(held.clone());
        let reply = executor.submit(
            root_id,
            Lane::Mutating,
            req.id.clone(),
            Box::new(move |ctx| crate::commands::hashline::handle_edit(&req, ctx)),
        );
        arrival
            .recv_timeout(Duration::from_secs(30))
            .expect("MV observed its baselines");
        let early = reply.recv_timeout(Duration::from_secs(1));
        assert!(
            matches!(early, Err(crossbeam_channel::RecvTimeoutError::Timeout)),
            "MV completed while admission was held for {held:?}: {early:?}"
        );
        std::fs::write(held, "// admitted writer\n").unwrap();
        drop(admission);

        let reply = reply.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!reply.success, "{reply:?}");
        assert_eq!(
            reply.data["stop_reason"], "hashline_baseline_drift",
            "{reply:?}"
        );
        assert_eq!(
            std::fs::read_to_string(held).unwrap(),
            "// admitted writer\n"
        );
        if hold_destination {
            assert_eq!(std::fs::read_to_string(&source).unwrap(), ORIGINAL);
        } else {
            assert!(
                !dest.exists(),
                "a stale source must not create the destination"
            );
        }
    }
}

#[test]
fn stale_write_ast_two_roots() {
    race(Tool::Ast);
}
#[test]
fn stale_write_append_two_roots() {
    race(Tool::Append);
}
#[test]
fn stale_write_symbol_two_roots() {
    race(Tool::Symbol);
}

#[test]
fn stale_write_single_writer_keeps_normal_undo() {
    for tool in [
        Tool::Edit,
        Tool::Write,
        Tool::Batch,
        Tool::Patch,
        Tool::Ast,
        Tool::Append,
        Tool::Symbol,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let path = root.join("single.ts");
        std::fs::write(&path, ORIGINAL).unwrap();
        let ctx = context(&root);
        let req = request(tool, &path, 2);
        let reply = run(&req, &ctx);
        assert!(reply.success, "{tool:?}: {reply:?}");
        assert_winner(tool, &path, 2);
        let mut backup = ctx.backup().lock();
        let history = backup.try_history(req.session(), &path).unwrap();
        assert_eq!(history.len(), 1, "{tool:?}");
        assert_eq!(history[0].content().unwrap(), ORIGINAL);
        backup.record_post_mutation_states();
        backup.restore_last_operation(req.session()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            ORIGINAL,
            "{tool:?}"
        );
        assert!(backup.try_history(req.session(), &path).unwrap().is_empty());
    }
}

#[test]
fn stale_write_after_backup_discards_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let path = root.join("after-backup.ts");
    std::fs::write(&path, ORIGINAL).unwrap();
    let ctx = context(&root);
    let checks = AtomicUsize::new(0);
    let changed_path = path.clone();
    set_before_check(
        &path,
        Some(Arc::new(move || {
            if checks.fetch_add(1, Ordering::SeqCst) == 1 {
                std::fs::write(&changed_path, "// external winner\n").unwrap();
            }
        })),
    );
    let _hook = Hook(path.clone());
    let req = request(Tool::Write, &path, 2);
    let reply = run(&req, &ctx);
    assert!(!reply.success, "{reply:?}");
    assert_eq!(reply.data["code"], "file_changed_since_read");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "// external winner\n"
    );
    assert!(ctx
        .backup()
        .lock()
        .try_history(req.session(), &path)
        .unwrap()
        .is_empty());
}

#[test]
fn stale_write_binary_original_is_also_observed() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let path = root.join("original.bin");
    std::fs::write(&path, [0xff, 0xfe]).unwrap();
    let ctx = context(&root);
    let changed_path = path.clone();
    set_before_check(
        &path,
        Some(Arc::new(move || {
            std::fs::write(&changed_path, [0xff, 0xaa]).unwrap();
        })),
    );
    let _hook = Hook(path.clone());
    let req = request(Tool::Write, &path, 2);
    let reply = run(&req, &ctx);
    assert_eq!(reply.data["code"], "file_changed_since_read", "{reply:?}");
    assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xaa]);
    assert!(ctx
        .backup()
        .lock()
        .try_history(req.session(), &path)
        .unwrap()
        .is_empty());
}

/// Saves `text` at `path` when the new content is ready in a temporary file and
/// is about to take the file's place.
struct SaveAtLastLook(std::path::PathBuf);

impl SaveAtLastLook {
    fn new(path: &Path, text: &'static str) -> Self {
        let saved = path.to_path_buf();
        set_before_last_look(
            path,
            Some(Arc::new(move || std::fs::write(&saved, text).unwrap())),
        );
        Self(path.to_path_buf())
    }
}

impl Drop for SaveAtLastLook {
    fn drop(&mut self) {
        set_before_last_look(&self.0, None);
    }
}

#[test]
fn stale_write_keeps_a_save_made_right_before_the_replacement() {
    const SAVED: &str = "// external winner\n";
    for tool in [Tool::Edit, Tool::Write, Tool::Batch, Tool::Symbol] {
        for existed in [true, false] {
            if !existed && !matches!(tool, Tool::Write) {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let path = root.join("last-look.ts");
            if existed {
                std::fs::write(&path, ORIGINAL).unwrap();
            }
            let ctx = context(&root);
            let _save = SaveAtLastLook::new(&path, SAVED);
            let req = request(tool, &path, 2);
            let reply = run(&req, &ctx);
            assert_eq!(
                reply.data["code"], "file_changed_since_read",
                "{tool:?}: {reply:?}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), SAVED, "{tool:?}");
            assert!(ctx
                .backup()
                .lock()
                .try_history(req.session(), &path)
                .unwrap()
                .is_empty());
        }
    }
}

/// The hunks of the other files still apply, and the reply says why this one
/// didn't.
#[test]
fn stale_write_patch_keeps_a_save_made_right_before_the_replacement() {
    const SAVED: &str = "// external winner\n";
    for add in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let first = root.join("a.ts");
        let saved = root.join("b.ts");
        std::fs::write(&first, ORIGINAL).unwrap();
        let change = "@@\n-export const value = 1;\n+export const value = 2;\n";
        let second = if add {
            format!("*** Add File: {}\n+// mine\n", saved.display())
        } else {
            std::fs::write(&saved, ORIGINAL).unwrap();
            format!("*** Update File: {}\n{change}", saved.display())
        };
        let ctx = context(&root);
        let _save = SaveAtLastLook::new(&saved, SAVED);
        let req: RawRequest = serde_json::from_value(json!({
            "id": "patch-last-look", "command": "apply_patch", "session_id": "patch-last-look",
            "patch_text": format!("*** Begin Patch\n*** Update File: {}\n{change}{second}*** End Patch", first.display()),
        }))
        .unwrap();
        let reply = run(&req, &ctx);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), SAVED, "{reply:?}");
        assert_ne!(std::fs::read_to_string(&first).unwrap(), ORIGINAL);
        assert_eq!(reply.data["partial"], true, "{reply:?}");
        let error = reply.data["failures"][0]["error"].as_str().unwrap();
        assert!(
            error.ends_with("b.ts changed on disk after this call read it; nothing was written. Read the file again and retry."),
            "{reply:?}"
        );
        assert!(ctx
            .backup()
            .lock()
            .try_history(req.session(), &saved)
            .unwrap()
            .is_empty());
    }
}

fn replace_at_check(path: &Path, text: &'static str) -> Hook {
    let changed_path = path.to_path_buf();
    set_before_check(
        path,
        Some(Arc::new(move || {
            std::fs::write(&changed_path, text).unwrap();
        })),
    );
    Hook(path.to_path_buf())
}

#[test]
fn stale_write_patch_multifile_refuses_before_any_write_or_delete() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let first = root.join("a.ts");
    let stale = root.join("z.ts");
    let deleted = root.join("delete.ts");
    let created = root.join("new.ts");
    for path in [&first, &stale, &deleted] {
        std::fs::write(path, ORIGINAL).unwrap();
    }
    let ctx = context(&root);
    let _hook = replace_at_check(&stale, "// external winner\n");
    let req: RawRequest = serde_json::from_value(json!({
        "id": "patch-multiple", "command": "apply_patch", "session_id": "patch-multiple",
        "patch_text": format!("*** Begin Patch\n*** Update File: {}\n@@\n-export const value = 1;\n+export const value = 2;\n*** Delete File: {}\n*** Add File: {}\n+// created\n*** Update File: {}\n@@\n-export const value = 1;\n+export const value = 2;\n*** End Patch", first.display(), deleted.display(), created.display(), stale.display())
    })).unwrap();
    let reply = run(&req, &ctx);
    assert!(!reply.success, "{reply:?}");
    assert_eq!(reply.data["code"], "file_changed_since_read");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), ORIGINAL);
    assert_eq!(std::fs::read_to_string(&deleted).unwrap(), ORIGINAL);
    assert_eq!(
        std::fs::read_to_string(&stale).unwrap(),
        "// external winner\n"
    );
    assert!(!created.exists());
    assert!(ctx
        .backup()
        .lock()
        .tracked_files(req.session())
        .unwrap()
        .is_empty());
}

#[test]
fn stale_write_patch_delete_observes_version() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let path = root.join("delete.ts");
    std::fs::write(&path, ORIGINAL).unwrap();
    let ctx = context(&root);
    let _hook = replace_at_check(&path, "// external winner\n");
    let req: RawRequest = serde_json::from_value(json!({
        "id": "delete", "command": "apply_patch", "patch_text": format!("*** Begin Patch\n*** Delete File: {}\n*** End Patch", path.display())
    })).unwrap();
    let reply = run(&req, &ctx);
    assert_eq!(reply.data["code"], "file_changed_since_read", "{reply:?}");
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "// external winner\n"
    );
    assert!(ctx
        .backup()
        .lock()
        .tracked_files(req.session())
        .unwrap()
        .is_empty());
}

#[test]
fn stale_write_creates_must_still_be_absent() {
    for patch in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let path = root.join("new.ts");
        let ctx = context(&root);
        let _hook = replace_at_check(&path, "// created by someone else\n");
        let req = if patch {
            serde_json::from_value(json!({"id": "create", "command": "apply_patch", "patch_text": format!("*** Begin Patch\n*** Add File: {}\n+// mine\n*** End Patch", path.display())})).unwrap()
        } else {
            request(Tool::Write, &path, 2)
        };
        let reply = run(&req, &ctx);
        assert_eq!(reply.data["code"], "file_changed_since_read", "{reply:?}");
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "// created by someone else\n"
        );
        assert!(ctx
            .backup()
            .lock()
            .tracked_files(req.session())
            .unwrap()
            .is_empty());
    }
}

#[test]
fn stale_write_opposite_patch_orders_finish_without_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let outer = std::fs::canonicalize(dir.path()).unwrap();
    let inner = outer.join("nested");
    std::fs::create_dir(&inner).unwrap();
    let a = inner.join("a.ts");
    let b = inner.join("b.ts");
    for path in [&a, &b] {
        std::fs::write(path, ORIGINAL).unwrap();
    }
    let executor = test_executor(4, 2, 3, 2);
    let roots = [
        ProjectRootId::from_path(&outer).unwrap(),
        ProjectRootId::from_path(&inner).unwrap(),
    ];
    executor.register_actor(roots[0].clone(), context(&outer));
    executor.register_actor(roots[1].clone(), context(&inner));
    let (arrived, arrival) = crossbeam_channel::bounded(2);
    let (release, released) = crossbeam_channel::bounded(2);
    set_before_check(
        &a,
        Some(Arc::new(move || {
            arrived.send(()).unwrap();
            released
                .recv_timeout(Duration::from_secs(30))
                .expect("release both patches");
        })),
    );
    let _hook = Hook(a.clone());
    let handles: Vec<_> = roots.into_iter().enumerate().map(|(index, root)| {
        let paths = if index == 0 { [&a, &b] } else { [&b, &a] };
        let hunks = paths.iter().map(|path| format!("*** Update File: {}\n@@\n-export const value = 1;\n+export const value = {};\n", path.display(), index + 2)).collect::<String>();
        let req: RawRequest = serde_json::from_value(json!({"id": format!("patch-{index}"), "command": "apply_patch", "session_id": format!("patch-{index}"), "patch_text": format!("*** Begin Patch\n{hunks}*** End Patch")})).unwrap();
        executor.submit(root, Lane::Mutating, req.id.clone(), Box::new(move |ctx| run(&req, ctx)))
    }).collect();
    for _ in 0..2 {
        arrival
            .recv_timeout(Duration::from_secs(30))
            .expect("both patches observed both files");
    }
    for _ in 0..2 {
        release.send(()).unwrap();
    }
    let replies: Vec<_> = handles
        .into_iter()
        .map(|handle| {
            handle
                .recv_timeout(Duration::from_secs(20))
                .expect("opposite patch order must not deadlock")
        })
        .collect();
    assert_eq!(
        replies.iter().filter(|reply| reply.success).count(),
        1,
        "{replies:?}"
    );
    let winner = replies.iter().position(|reply| reply.success).unwrap() + 2;
    let loser = replies.iter().find(|reply| !reply.success).unwrap();
    assert_eq!(loser.data["code"], "file_changed_since_read");
    for path in [&a, &b] {
        assert_winner(Tool::Patch, path, winner);
    }
}

//! Integration tests for the `move_file` command, focused on error-message
//! quality (BUG-7 from the dogfooding triage).

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use aft::commands::move_file::handle_move_file;
use aft::config::Config;
use aft::context::AppContext;
use aft::lsp::client::LspEvent;
use aft::lsp::registry::ServerKind;
use aft::parser::TreeSitterProvider;
use aft::protocol::RawRequest;
use serde_json::json;

use crate::helpers::AftProcess;

fn configure(aft: &mut AftProcess, root: &std::path::Path) {
    let resp = aft.configure(root);
    assert_eq!(resp["success"], true, "configure should succeed: {resp:?}");
}

fn send(aft: &mut AftProcess, request: serde_json::Value) -> serde_json::Value {
    aft.send(&serde_json::to_string(&request).expect("serialize request"))
}

fn fake_server_path() -> PathBuf {
    crate::test_helpers::fake_lsp::fake_server_binary()
}

fn watched_file_change_count(events: &[serde_json::Value]) -> usize {
    events
        .iter()
        .filter_map(|event| event["changes"].as_array())
        .map(Vec::len)
        .sum()
}

fn collect_watched_file_events(
    ctx: &AppContext,
    expected_changes: usize,
) -> Vec<serde_json::Value> {
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        for event in ctx.lsp().drain_events() {
            if let LspEvent::Notification { method, params, .. } = event {
                if method == "custom/watchedFilesChanged" {
                    collected.push(params.expect("watched event params"));
                    if watched_file_change_count(&collected) >= expected_changes {
                        return collected;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    let actual_changes = watched_file_change_count(&collected);
    panic!(
        "timed out waiting for {expected_changes} watched-file changes; saw {actual_changes}: {collected:?}"
    );
}

fn notify_and_wait_for_publish(ctx: &AppContext, file_path: &Path, content: &str) {
    let outcome =
        ctx.lsp_notify_and_collect_diagnostics(file_path, content, Duration::from_secs(2));
    assert!(
        outcome.complete(),
        "timed out waiting for publishDiagnostics: {outcome:?}"
    );
}

#[test]
fn move_file_config_rename_notifies_deleted_and_created_in_one_event() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let source = root.join("src").join("open.ts");
    let src_config = root.join("tsconfig.json");
    let dst_config = root.join("tsconfig.base.json");
    std::fs::create_dir_all(source.parent().unwrap()).expect("create src");
    std::fs::write(&source, "export const open = 1;\n").expect("write source");
    std::fs::write(&src_config, "{\"compilerOptions\":{}}\n").expect("write tsconfig");

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    ctx.lsp()
        .override_binary(ServerKind::TypeScript(None), fake_server_path());
    notify_and_wait_for_publish(&ctx, &source, "export const open = 2;\n");

    let req: RawRequest = serde_json::from_value(json!({
        "id": "move-tsconfig",
        "command": "move_file",
        "file": src_config.display().to_string(),
        "destination": dst_config.display().to_string(),
    }))
    .expect("request parses");
    let response = handle_move_file(&req, &ctx);
    let resp = serde_json::to_value(&response).expect("response serializes");
    assert_eq!(resp["success"], true, "move should succeed: {resp:?}");

    let events = collect_watched_file_events(&ctx, 2);
    let mut changes = Vec::new();
    for event in events {
        changes.extend(event["changes"].as_array().expect("changes array").clone());
    }
    assert_eq!(changes.len(), 2, "expected deleted+created events");
    assert!(changes.iter().any(|change| change["uri"]
        .as_str()
        .is_some_and(|uri| uri.ends_with("/tsconfig.json"))
        && change["type"] == 3));
    assert!(changes.iter().any(|change| change["uri"]
        .as_str()
        .is_some_and(|uri| uri.ends_with("/tsconfig.base.json"))
        && change["type"] == 1));
}

/// A file that is too large for a backup exists only once after a move. Undo
/// can't bring it back to its old place, and must not delete it either.
#[test]
fn undo_after_a_move_without_a_backup_keeps_the_only_copy() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let mut aft = AftProcess::spawn();
    let configured = send(
        &mut aft,
        json!({
            "id": "cfg-small-backups",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": [{
                "tier": "user",
                "source": "test",
                "doc": json!({"backup": {"max_file_size": 8}}).to_string(),
            }],
        }),
    );
    assert_eq!(configured["success"], true, "configure: {configured:?}");

    let source = root.join("before.ts");
    let moved = root.join("moved.ts");
    let patched = root.join("patched.ts");
    let symbol = root.join("symbol.ts");
    let content = "export function only(): number {\n  return 1;\n}\nexport const rest = 2;\n";
    std::fs::write(&source, content).expect("write source");
    let undo = |aft: &mut AftProcess| send(aft, json!({"id": "undo", "command": "undo"}));

    let reply = send(
        &mut aft,
        json!({
            "id": "move",
            "command": "move_file",
            "file": source.display().to_string(),
            "destination": moved.display().to_string(),
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    assert_eq!(reply["backup_skipped_reason"], "too_large", "{reply:?}");
    let undone = undo(&mut aft);
    assert_eq!(
        std::fs::read_to_string(&moved).unwrap(),
        content,
        "{undone:?}"
    );
    assert_eq!(undone["success"], false, "{undone:?}");

    let reply = send(
        &mut aft,
        json!({
            "id": "patch",
            "command": "apply_patch",
            "patch_text": "*** Begin Patch\n*** Update File: moved.ts\n*** Move to: patched.ts\n@@\n-export const rest = 2;\n+export const rest = 3;\n*** End Patch",
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let content = content.replace("rest = 2", "rest = 3");
    let undone = undo(&mut aft);
    assert_eq!(
        std::fs::read_to_string(&patched).unwrap(),
        content,
        "{undone:?}"
    );

    // The same, onto a path whose own small file goes in the same patch.
    let small = root.join("small.ts");
    std::fs::write(&small, "x\n").expect("write small file");
    let reply = send(
        &mut aft,
        json!({
            "id": "replace",
            "command": "apply_patch",
            "patch_text": "*** Begin Patch\n*** Delete File: small.ts\n*** Update File: patched.ts\n*** Move to: small.ts\n@@\n-export const rest = 3;\n+export const rest = 4;\n*** End Patch",
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let content = content.replace("rest = 3", "rest = 4");
    let undone = undo(&mut aft);
    assert_eq!(undone["success"], false, "{undone:?}");
    assert_eq!(
        std::fs::read_to_string(&small).unwrap(),
        content,
        "{undone:?}"
    );
    let patched = small;

    let reply = send(
        &mut aft,
        json!({
            "id": "symbol",
            "command": "move_symbol",
            "file": patched.display().to_string(),
            "symbol": "only",
            "destination": symbol.display().to_string(),
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let undone = undo(&mut aft);
    let kept = std::fs::read_to_string(&symbol).unwrap_or_default();
    assert!(kept.contains("function only"), "{kept} {undone:?}");

    assert!(aft.shutdown().success());
}

/// Deleting the undo history of the old path takes away undo's way to bring the
/// file back there. Undo must not still delete it at its new path.
#[test]
fn undo_after_the_source_history_is_purged_keeps_the_moved_file() {
    let content = "export function only(): number {\n  return 1;\n}\nexport const rest = 2;\n";
    for command in ["move_file", "apply_patch", "move_symbol"] {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let root = tmp.path();
        let source = root.join("before.ts");
        let moved = root.join("moved.ts");
        std::fs::write(&source, content).expect("write source");
        let mut aft = AftProcess::spawn();
        configure(&mut aft, root);
        let reply = send(
            &mut aft,
            json!({
                "id": "move",
                "command": command,
                "file": source.display().to_string(),
                "symbol": "only",
                "destination": moved.display().to_string(),
                "patch_text": "*** Begin Patch\n*** Update File: before.ts\n*** Move to: moved.ts\n@@\n-export const rest = 2;\n+export const rest = 3;\n*** End Patch",
            }),
        );
        assert_eq!(reply["success"], true, "{command}: {reply:?}");
        let left = std::fs::read_to_string(&moved).expect("read moved file");

        let purged = send(
            &mut aft,
            json!({
                "id": "purge",
                "command": "safety_purge",
                "file": source.display().to_string(),
            }),
        );
        assert_eq!(purged["success"], true, "{command}: {purged:?}");
        assert_eq!(purged["undo_stacks_removed"], 1, "{command}: {purged:?}");
        for params in [
            json!({"id": "undo", "command": "undo"}),
            json!({"id": "undo", "command": "undo", "file": moved.display().to_string()}),
        ] {
            let undone = send(&mut aft, params);
            assert_eq!(undone["code"], "no_undo_history", "{command}: {undone:?}");
            assert_eq!(
                std::fs::read_to_string(&moved).unwrap(),
                left,
                "{command}: {undone:?}"
            );
        }
        assert!(aft.shutdown().success());
    }
}

/// A move can replace a file that the same operation backed up. After the
/// history of the old path is purged, undo brings that older file back, and
/// must first save the moved one, which nothing else holds any more.
#[test]
fn undo_after_the_source_history_is_purged_saves_a_file_moved_over_another() {
    let content = "export function only(): number {\n  return 1;\n}\nexport const rest = 2;\n";
    let older = "export const older = 0;\n";
    for command in ["apply_patch", "move_symbol"] {
        for per_file in [false, true] {
            let tmp = tempfile::tempdir().expect("create temp dir");
            let storage = tempfile::tempdir().expect("create storage dir");
            let root = tmp.path();
            let source = root.join("before.ts");
            let moved = root.join("moved.ts");
            std::fs::write(&source, content).expect("write source");
            std::fs::write(&moved, older).expect("write older file");
            let start = || {
                let mut aft = AftProcess::spawn();
                let configured = send(
                    &mut aft,
                    json!({
                        "id": "cfg",
                        "command": "configure",
                        "harness": "opencode",
                        "project_root": root.display().to_string(),
                        "storage_dir": storage.path().display().to_string(),
                    }),
                );
                assert_eq!(configured["success"], true, "configure: {configured:?}");
                aft
            };
            let mut aft = start();
            let reply = send(
                &mut aft,
                json!({
                    "id": "move",
                    "command": command,
                    "file": source.display().to_string(),
                    "symbol": "only",
                    "destination": moved.display().to_string(),
                    "patch_text": "*** Begin Patch\n*** Delete File: moved.ts\n*** Update File: before.ts\n*** Move to: moved.ts\n@@\n-export const rest = 2;\n+export const rest = 3;\n*** End Patch",
                }),
            );
            assert_eq!(reply["success"], true, "{command}: {reply:?}");
            let left = std::fs::read_to_string(&moved).expect("read moved file");
            assert!(left.contains("function only"), "{command}: {left}");
            let purged = send(
                &mut aft,
                json!({
                    "id": "purge",
                    "command": "safety_purge",
                    "file": source.display().to_string(),
                }),
            );
            assert_eq!(purged["success"], true, "{command}: {purged:?}");
            assert!(aft.shutdown().success());

            let mut aft = start();
            let mut undo = json!({"id": "undo", "command": "undo"});
            if per_file {
                undo["file"] = json!(moved.display().to_string());
            }
            let undone = send(&mut aft, undo);
            assert_eq!(undone["success"], true, "{command}: {undone:?}");
            assert_eq!(std::fs::read_to_string(&moved).unwrap(), older, "{command}");
            let checkpoint = undone["external_change_checkpoint"]
                .as_str()
                .unwrap_or_else(|| panic!("{command}: the only copy was not saved: {undone:?}"));
            let restored = send(
                &mut aft,
                json!({"id": "back", "command": "restore_checkpoint", "name": checkpoint}),
            );
            assert_eq!(restored["success"], true, "{command}: {restored:?}");
            assert_eq!(std::fs::read_to_string(&moved).unwrap(), left, "{command}");
            assert!(aft.shutdown().success());
        }
    }
}

/// A new file at the old path can push the move's backup out of a short
/// history. The file at the new path is then the only copy, so undo saves it
/// before it removes it.
#[test]
fn undo_saves_a_moved_file_whose_source_backup_was_pushed_out() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let source = root.join("before.txt");
    let moved = root.join("moved.txt");
    std::fs::write(&source, "only copy\n").expect("write source");
    let mut aft = AftProcess::spawn();
    let configured = send(
        &mut aft,
        json!({
            "id": "cfg-short-history",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": [{
                "tier": "user",
                "source": "test",
                "doc": json!({"backup": {"max_depth": 1}}).to_string(),
            }],
        }),
    );
    assert_eq!(configured["success"], true, "configure: {configured:?}");
    let reply = send(
        &mut aft,
        json!({
            "id": "move",
            "command": "move_file",
            "file": source.display().to_string(),
            "destination": moved.display().to_string(),
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let reply = send(
        &mut aft,
        json!({
            "id": "new",
            "command": "write",
            "file": source.display().to_string(),
            "content": "another file\n",
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let undone = send(&mut aft, json!({"id": "undo", "command": "undo"}));
    assert_eq!(undone["success"], true, "{undone:?}");
    assert!(!source.exists(), "{undone:?}");

    let undone = send(&mut aft, json!({"id": "undo", "command": "undo"}));
    assert_eq!(undone["success"], true, "{undone:?}");
    let checkpoint = undone["external_change_checkpoint"]
        .as_str()
        .unwrap_or_else(|| panic!("the only copy was not saved: {undone:?}"));
    let restored = send(
        &mut aft,
        json!({"id": "back", "command": "restore_checkpoint", "name": checkpoint}),
    );
    assert_eq!(restored["success"], true, "{restored:?}");
    assert_eq!(std::fs::read_to_string(&moved).unwrap(), "only copy\n");
    assert!(aft.shutdown().success());
}

/// Where names that differ only by case are one file, as on macOS and Windows,
/// undo brings the old name back.
#[test]
fn undo_after_a_change_of_case_restores_the_old_name() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    std::fs::write(root.join("Name.txt"), "content\n").expect("write source");
    let mut aft = AftProcess::spawn();
    configure(&mut aft, root);
    let reply = send(
        &mut aft,
        json!({
            "id": "case",
            "command": "move_file",
            "file": root.join("Name.txt").display().to_string(),
            "destination": root.join("name.txt").display().to_string(),
        }),
    );
    assert_eq!(reply["success"], true, "{reply:?}");
    let undone = send(&mut aft, json!({"id": "undo", "command": "undo"}));
    assert_eq!(undone["success"], true, "{undone:?}");
    let names: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.eq_ignore_ascii_case("name.txt"))
        .collect();
    assert_eq!(names, ["Name.txt"], "{undone:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("Name.txt")).unwrap(),
        "content\n"
    );
    assert!(aft.shutdown().success());
}

/// The same with undo of that one file, also after a restart. The file answers
/// to both names there.
#[test]
fn undo_of_one_file_after_a_change_of_case_restores_the_old_name() {
    for command in ["move_file", "apply_patch"] {
        for asked in ["name.txt", "Name.txt"] {
            let tmp = tempfile::tempdir().expect("create temp dir");
            let storage = tempfile::tempdir().expect("create storage dir");
            let root = tmp.path();
            std::fs::write(root.join("Name.txt"), "content\n").expect("write source");
            if !root.join("NAME.TXT").exists() {
                assert!(
                    std::env::var_os("AFT_REQUIRE_CASE_INSENSITIVE_TEST_VOLUME").is_none(),
                    "test volume must be case insensitive"
                );
                return;
            }
            let start = || {
                let mut aft = AftProcess::spawn();
                let configured = send(
                    &mut aft,
                    json!({
                        "id": "cfg",
                        "command": "configure",
                        "harness": "opencode",
                        "project_root": root.display().to_string(),
                        "storage_dir": storage.path().display().to_string(),
                    }),
                );
                assert_eq!(configured["success"], true, "configure: {configured:?}");
                aft
            };
            let mut aft = start();
            let reply = send(
                &mut aft,
                json!({
                    "id": "case",
                    "command": command,
                    "file": root.join("Name.txt").display().to_string(),
                    "destination": root.join("name.txt").display().to_string(),
                    "patch_text": "*** Begin Patch\n*** Update File: Name.txt\n*** Move to: name.txt\n@@\n-content\n+changed\n*** End Patch",
                }),
            );
            assert_eq!(reply["success"], true, "{command}: {reply:?}");
            assert!(aft.shutdown().success());

            let mut aft = start();
            let file = root.join(asked).display().to_string();
            let shown = send(
                &mut aft,
                json!({"id": "show", "command": "undo_preview", "file": file}),
            );
            assert_eq!(shown["success"], true, "{command}: {shown:?}");
            let undone = send(
                &mut aft,
                json!({"id": "undo", "command": "undo", "file": file}),
            );
            assert_eq!(undone["success"], true, "{command}: {undone:?}");
            let names: Vec<_> = std::fs::read_dir(root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.eq_ignore_ascii_case("name.txt"))
                .collect();
            assert_eq!(names, ["Name.txt"], "{command}: {undone:?}");
            assert_eq!(
                std::fs::read_to_string(root.join("Name.txt")).unwrap(),
                "content\n",
                "{command}"
            );
            assert!(aft.shutdown().success());
        }
    }
}

#[test]
fn undo_after_move_file_restores_source_and_removes_destination() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let source = root.join("before.txt");
    let destination = root.join("nested").join("after.txt");
    std::fs::write(&source, "move me\n").expect("write source");

    let mut aft = AftProcess::spawn();
    configure(&mut aft, root);

    let move_resp = send(
        &mut aft,
        json!({
            "id": "move-before-undo",
            "command": "move_file",
            "file": source.display().to_string(),
            "destination": destination.display().to_string(),
        }),
    );
    assert_eq!(move_resp["success"], true, "move failed: {move_resp:?}");
    assert!(!source.exists(), "source should be moved away");
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "move me\n");

    let undo = send(
        &mut aft,
        json!({
            "id": "undo-move-operation",
            "command": "undo",
        }),
    );
    assert_eq!(undo["success"], true, "undo failed: {undo:?}");
    assert_eq!(undo["operation"], true);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "move me\n");
    assert!(
        !destination.exists(),
        "destination should be removed by move tombstone undo"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn restricted_move_file_moves_symlink_instead_of_its_target() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let target = root.join("target.txt");
    let source = root.join("before-link.txt");
    let destination = root.join("after-link.txt");
    std::fs::write(&target, "target contents\n").expect("write target");
    std::os::unix::fs::symlink("target.txt", &source).expect("create source symlink");

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let req: RawRequest = serde_json::from_value(json!({
        "id": "move-restricted-symlink",
        "command": "move_file",
        "file": source.display().to_string(),
        "destination": destination.display().to_string(),
    }))
    .expect("request parses");

    let response = handle_move_file(&req, &ctx);
    let resp = serde_json::to_value(&response).expect("response serializes");
    assert_eq!(resp["success"], true, "move should succeed: {resp:?}");
    assert!(
        std::fs::symlink_metadata(&source).is_err(),
        "source symlink should be moved away"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "target contents\n",
        "moving the link must not move its target"
    );
    assert!(
        std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink(),
        "destination should be the moved symlink"
    );
    assert_eq!(
        std::fs::read_link(&destination).unwrap(),
        std::path::PathBuf::from("target.txt")
    );
}

#[cfg(unix)]
#[test]
fn undo_after_move_file_restores_symlink_source_and_removes_destination() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();
    let target = root.join("target.txt");
    let source = root.join("before-link.txt");
    let destination = root.join("nested").join("after-link.txt");
    std::fs::write(&target, "target contents\n").expect("write target");
    std::os::unix::fs::symlink(&target, &source).expect("create source symlink");

    let mut aft = AftProcess::spawn();
    configure(&mut aft, root);

    let move_resp = send(
        &mut aft,
        json!({
            "id": "move-symlink-before-undo",
            "command": "move_file",
            "file": source.display().to_string(),
            "destination": destination.display().to_string(),
        }),
    );
    assert_eq!(move_resp["success"], true, "move failed: {move_resp:?}");
    assert!(!source.exists(), "source symlink should be moved away");
    assert!(
        std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink(),
        "destination should be the moved symlink"
    );

    let undo = send(
        &mut aft,
        json!({
            "id": "undo-symlink-move-operation",
            "command": "undo",
        }),
    );
    assert_eq!(undo["success"], true, "undo failed: {undo:?}");
    assert!(
        std::fs::symlink_metadata(&source)
            .unwrap()
            .file_type()
            .is_symlink(),
        "source should be restored as a symlink"
    );
    assert_eq!(std::fs::read_link(&source).unwrap(), target);
    assert!(
        !destination.exists(),
        "destination symlink should be removed"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "target contents\n"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[cfg(target_os = "linux")]
#[test]
fn move_file_cross_fs_copy_delete_failure_reports_partial_success() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    if !Path::new("/dev/shm").exists() {
        return;
    }

    let src_tmp = tempfile::tempdir().expect("create source temp dir");
    let dst_tmp = tempfile::tempdir_in("/dev/shm").expect("create destination temp dir");
    let src_path = src_tmp.path().join("source.txt");
    let dst_path = dst_tmp.path().join("destination.txt");
    std::fs::write(&src_path, "content\n").expect("write source");

    let src_parent = src_path.parent().expect("source parent");
    let original_mode = std::fs::metadata(src_parent)
        .expect("source parent metadata")
        .permissions()
        .mode();
    std::fs::set_permissions(src_parent, std::fs::Permissions::from_mode(0o555))
        .expect("make source parent undeletable");

    let mut aft = AftProcess::spawn();
    configure(&mut aft, src_tmp.path());

    let request = json!({
        "id": "move-partial-delete",
        "command": "move_file",
        "file": src_path.display().to_string(),
        "destination": dst_path.display().to_string(),
    });
    // This root is configured for an OpenCode host, whose outside-access
    // decision the engine owns: the destination outside the project first
    // comes back as a two-phase ask, and the plugin retries with the echoed
    // grant id once the user allows it.
    let ask = aft.send_with_timeout(&request.to_string(), std::time::Duration::from_secs(120));
    assert_eq!(ask["code"], "permission_required", "{ask:?}");
    assert!(!dst_path.exists(), "nothing is written before approval");
    let mut approved = request.clone();
    approved["permissions_granted"] = json!(ask["asks"]
        .as_array()
        .expect("asks")
        .iter()
        .map(|ask| ask["grant_id"].clone())
        .collect::<Vec<_>>());
    let resp = aft.send_with_timeout(&approved.to_string(), std::time::Duration::from_secs(120));

    std::fs::set_permissions(src_parent, std::fs::Permissions::from_mode(original_mode))
        .expect("restore source parent permissions");

    assert_eq!(
        resp["success"], true,
        "copy succeeded, delete failed: {resp:?}"
    );
    assert_eq!(resp["moved"], true);
    assert_eq!(resp["complete"], false);
    assert_eq!(resp["source_delete_failed"], true);
    assert!(resp["warning"]
        .as_str()
        .is_some_and(|warning| warning.contains("Both paths now exist")));
    assert!(src_path.exists(), "source remains after partial move");
    assert!(dst_path.exists(), "destination was written");

    let status = aft.shutdown();
    assert!(status.success());
}

/// Repro for the dogfooding complaint: an agent renamed `omo.png → alfonso.png`
/// earlier in a session, then later tried the same rename again. The
/// pre-existing message was just `move_file: source file not found: omo.png`,
/// which is technically correct but doesn't surface the obvious likely
/// cause (already-moved). The agent had to do an `ls` round-trip to
/// figure that out.
///
/// New behavior: when the source is missing AND the destination already
/// exists, the error message includes a hint suggesting the file may have
/// been moved earlier. Code stays `file_not_found` so the machine-readable
/// error class is unchanged.
#[test]
fn move_file_already_moved_hints_at_destination() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();

    // Simulate the "already moved" state: source missing, destination
    // present with the file the agent intended to move there.
    let dst_path = root.join("alfonso.png");
    std::fs::write(&dst_path, b"fake png bytes").expect("write destination");

    let mut aft = AftProcess::spawn();
    configure(&mut aft, root);

    let src_abs = root.join("omo.png").display().to_string();
    let dst_abs = root.join("alfonso.png").display().to_string();
    let resp = send(
        &mut aft,
        json!({
            "id": "move-already-done",
            "command": "move_file",
            "file": src_abs,
            "destination": dst_abs,
        }),
    );

    assert_eq!(resp["success"], false, "rename should fail: {resp:?}");
    assert_eq!(resp["code"], "file_not_found");

    let message = resp["message"].as_str().expect("error message string");

    // Original info still present so machine consumers don't break.
    assert!(
        message.contains("source file not found"),
        "should still say source not found: {message}"
    );
    assert!(
        message.contains("omo.png"),
        "should name the source: {message}"
    );

    // New: hints at the most likely cause without forcing the agent to
    // round-trip through `ls`/`stat` to figure it out.
    assert!(
        message.contains("alfonso.png"),
        "should mention the destination: {message}"
    );
    assert!(
        message.contains("already exists"),
        "should explicitly state the destination already exists: {message}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

/// Counterpart: when the source is missing AND the destination is ALSO
/// missing, the agent didn't pre-rename anything — they just typed the
/// wrong path. The hint must NOT be added in that case (otherwise it
/// would mislead the agent into believing they had moved a non-existent
/// file).
#[test]
fn move_file_missing_source_without_existing_destination_keeps_short_message() {
    let tmp = tempfile::tempdir().expect("create temp dir");
    let root = tmp.path();

    let mut aft = AftProcess::spawn();
    configure(&mut aft, root);

    let src_abs = root.join("nope.png").display().to_string();
    let dst_abs = root.join("also-nope.png").display().to_string();
    let resp = send(
        &mut aft,
        json!({
            "id": "move-missing",
            "command": "move_file",
            "file": src_abs,
            "destination": dst_abs,
        }),
    );

    assert_eq!(resp["success"], false, "rename should fail: {resp:?}");
    assert_eq!(resp["code"], "file_not_found");

    let message = resp["message"].as_str().expect("error message string");

    assert!(
        message.contains("source file not found"),
        "should say source not found: {message}"
    );
    assert!(
        !message.contains("already exists"),
        "must NOT add the destination-exists hint when destination doesn't exist: {message}"
    );
    assert!(
        !message.contains("already moved"),
        "must NOT speculate about prior moves when there's no destination evidence: {message}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

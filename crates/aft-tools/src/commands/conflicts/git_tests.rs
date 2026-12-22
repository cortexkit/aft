use super::*;
use crate::config::Config;
use crate::context::default_language_provider_factory;
use serde_json::{json, Value};
use std::process::Output;

fn context(root: &Path) -> AppContext {
    crate::test_context(
        default_language_provider_factory(),
        Config {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        },
    )
}

fn conflicts(ctx: &AppContext, params: Value) -> Response {
    handle_git_conflicts(
        ctx,
        &RawRequest {
            id: "conflicts".into(),
            command: "git_conflicts".into(),
            lsp_hints: None,
            session_id: None,
            params,
        },
    )
}

fn git_output(root: &Path, args: &[&str]) -> Output {
    let mut command = crate::effective_path::new_command("git").build();
    aft_base::test_env::apply_hermetic_git_env(&mut command)
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture git")
}

fn git(root: &Path, args: &[&str]) {
    let output = git_output(root, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fresh_linked_worktree_uses_its_own_index_after_session_root_disappears() {
    let temp = tempfile::tempdir().unwrap();
    let session_root = temp.path().join("session");
    let primary = temp.path().join("primary");
    let linked = temp.path().join("linked");
    std::fs::create_dir(&session_root).unwrap();
    std::fs::create_dir(&primary).unwrap();

    git(&primary, &["init", "--quiet"]);
    git(&primary, &["config", "user.name", "AFT Test"]);
    git(&primary, &["config", "user.email", "aft@example.com"]);
    let file = primary.join("conflicted.txt");
    std::fs::write(&file, "base\n").unwrap();
    git(&primary, &["add", "conflicted.txt"]);
    git(&primary, &["commit", "-qm", "base"]);
    git(&primary, &["checkout", "-qb", "other"]);
    std::fs::write(&file, "other side\n").unwrap();
    git(&primary, &["commit", "-qam", "other"]);
    git(&primary, &["checkout", "--quiet", "--detach", "HEAD^"]);
    std::fs::write(&file, "this side\n").unwrap();
    git(&primary, &["commit", "-qam", "this side"]);

    let ctx = context(&session_root);
    std::fs::remove_dir_all(&session_root).unwrap();
    assert!(!linked.exists());
    git(
        &primary,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let merge = git_output(&linked, &["merge", "other"]);
    assert_eq!(merge.status.code(), Some(1), "{merge:?}");

    let reply = conflicts(&ctx, json!({"path": linked}));
    assert!(reply.success, "{}", reply.data);
    assert_eq!(reply.data["unmerged_count"], 1, "{}", reply.data);
    assert_eq!(reply.data["files"][0]["file"], "conflicted.txt");
    assert_eq!(reply.data["files"][0]["regions"][0]["start_line"], 1);
    assert_eq!(reply.data["files"][0]["regions"][0]["end_line"], 5);
}

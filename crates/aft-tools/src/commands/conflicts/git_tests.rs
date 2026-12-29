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
fn staged_files_still_report_wide_conflict_markers() {
    for width in [7, 9] {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let ctx = context(&repo);
        let file = repo.join("note.txt");
        git(&repo, &["init", "--quiet"]);
        git(&repo, &["config", "user.name", "AFT Test"]);
        git(&repo, &["config", "user.email", "aft@example.com"]);
        std::fs::write(
            repo.join(".gitattributes"),
            format!("note.txt conflict-marker-size={width}\n"),
        )
        .unwrap();
        std::fs::write(&file, "base\n").unwrap();
        git(&repo, &["add", ".gitattributes", "note.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        git(&repo, &["checkout", "-qb", "other"]);
        std::fs::write(&file, "other side\n").unwrap();
        git(&repo, &["commit", "-qam", "other"]);
        git(&repo, &["checkout", "--quiet", "--detach", "HEAD^"]);
        std::fs::write(&file, "this side\n").unwrap();
        git(&repo, &["commit", "-qam", "this side"]);
        assert_eq!(
            git_output(&repo, &["merge", "other"]).status.code(),
            Some(1)
        );
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.starts_with(&format!("{} HEAD", "<".repeat(width))));
        assert_eq!(conflicts(&ctx, json!({})).data["unmerged_count"], 1);

        git(&repo, &["add", "note.txt"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
        let reply = conflicts(&ctx, json!({}));
        assert!(reply.success, "{}", reply.data);
        assert_eq!(reply.data["unmerged_count"], 0);
        assert!(
            reply.data["text"]
                .as_str()
                .unwrap()
                .contains("note.txt [1 marker region]"),
            "width {width}: {}",
            reply.data
        );
    }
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

#[test]
fn missing_discovery_folder_is_reported_by_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("session");
    let explicit = root.join("not-created");
    std::fs::create_dir(&root).unwrap();
    let ctx = context(&root);
    std::fs::remove_dir_all(&root).unwrap();

    for (params, path) in [(json!({}), &root), (json!({"path": explicit}), &explicit)] {
        let reply = conflicts(&ctx, params);
        assert!(!reply.success, "{}", reply.data);
        assert_eq!(
            reply.data["message"],
            format!("this folder doesn't exist: {}", path.display())
        );
    }
}

#[cfg(unix)]
#[test]
fn missing_git_is_reported_when_the_discovery_folder_exists() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path());
    let empty_bin = temp.path().join("empty-bin");
    std::fs::create_dir(&empty_bin).unwrap();

    let reply = crate::developer_tools::with_git_usable_for_test(true, || {
        crate::git_probe::with_child_env_for_test(&[("PATH", empty_bin.as_os_str())], || {
            conflicts(&ctx, json!({}))
        })
    });
    assert!(!reply.success, "{}", reply.data);
    assert_eq!(reply.data["message"], "git wasn't found");
}

#[test]
fn removed_subdirectory_does_not_widen_sweep_in_the_same_worktree() {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet"]);
    std::fs::write(
        repo.path().join("not-in-scope.txt"),
        "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\n",
    )
    .unwrap();
    git(repo.path(), &["add", "not-in-scope.txt"]);
    let subdir = repo.path().join("session-subdir");
    std::fs::create_dir(&subdir).unwrap();
    let ctx = context(&subdir);
    std::fs::remove_dir_all(subdir).unwrap();

    let reply = conflicts(&ctx, json!({"path": repo.path()}));
    assert!(reply.success, "{}", reply.data);
    assert_eq!(reply.data["files"], json!([]));
    assert!(reply.data.get("sweep_error").is_none(), "{}", reply.data);
}

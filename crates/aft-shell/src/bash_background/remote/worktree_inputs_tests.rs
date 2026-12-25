use super::*;
use crate::bash_background::registry::remote::fixture::*;
use crate::bash_background::{HardKill, TaskSlot};
use crate::exec_remote::types::{NAMED_IGNORED_FILES_CAPABILITY, SUBMISSION_KEY_CAPABILITY};
use crate::exec_remote::wire_fixture::{daemon_with_capabilities, Daemon, Script};
use aft_base::test_links::{link_dir, link_file, RealPath};
use serde_json::json;

async fn runner(script: Script, supports_ignored: bool) -> Daemon {
    let mut claims = vec!["exec-remote/v1", SUBMISSION_KEY_CAPABILITY];
    if supports_ignored {
        claims.push(NAMED_IGNORED_FILES_CAPABILITY);
    }
    daemon_with_capabilities(script, &claims, 1).await
}

fn install_list(root: &Path, list: &str) {
    fs::write(root.join(".gitignore"), "/ignored/\n").unwrap();
    fs::write(root.join(LIST), list).unwrap();
    fs::create_dir_all(root.join("ignored")).unwrap();
    fs::write(root.join("ignored/input.txt"), "safe input").unwrap();
}

async fn completed(root: &Path, daemon: &Daemon) -> String {
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task = start_with_launch(&registry, root, launch, HardKill::Default);
    let done = terminal(&registry, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    remote_worker_exited(&task).await;
    done.output_preview
}

#[tokio::test]
async fn worktree_include_only_sends_ignored_files_to_capable_runner() {
    let dir = tempfile::tempdir().unwrap();
    git_fixture(dir.path());
    install_list(dir.path(), "ignored/\ntracked.txt\n");
    for supports_ignored in [false, true] {
        let daemon = runner(Script::Plain, supports_ignored).await;
        let output = completed(dir.path(), &daemon).await;
        let requests = exec_runs(&daemon);
        assert_eq!(requests.len(), 1);
        if supports_ignored {
            assert_eq!(requests[0]["ignored_files"], json!(["ignored/input.txt"]));
            assert!(
                output.contains(
                    "Read .worktreeinclude.\n  requested for upload: \"ignored/input.txt\""
                ),
                "{output}"
            );
        } else {
            assert!(requests[0].get("ignored_files").is_none(), "{requests:?}");
            assert!(!output.contains(LIST), "{output}");
        }
    }
}

#[tokio::test]
async fn worktree_include_reports_credentials_symlinks_and_both_caps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    git_fixture(&root);
    install_list(&root, "ignored/\n../outside.txt\n");
    for path in [".env.local", "session.jwt", "id_ed25519.pub"] {
        fs::write(root.join("ignored").join(path), "test data").unwrap();
    }
    fs::write(dir.path().join("outside.txt"), "outside checkout").unwrap();
    link_file(
        dir.path().join("outside.txt"),
        root.join("ignored/outside-link"),
    )
    .unwrap();
    link_dir(dir.path(), root.join("ignored/outside-dir")).unwrap();
    link_file(
        root.join("ignored/input.txt"),
        root.join("ignored/local-link"),
    )
    .unwrap();
    fs::File::create(root.join("ignored/00-big"))
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    for n in 0..64 {
        fs::write(root.join(format!("ignored/z{n:02}")), "x").unwrap();
    }
    let daemon = runner(Script::Plain, true).await;
    let output = completed(&root, &daemon).await;
    let requests = exec_runs(&daemon);
    assert_eq!(requests.len(), 1);
    let expected: Vec<_> = std::iter::once("ignored/input.txt".to_owned())
        .chain((0..63).map(|n| format!("ignored/z{n:02}")))
        .collect();
    assert_eq!(requests[0]["ignored_files"], json!(expected));
    for (path, reason) in [
        (".env.local", "secret-looking name"),
        ("session.jwt", "secret-looking name"),
        ("id_ed25519.pub", "secret-looking name"),
        ("local-link", "symlink"),
        ("outside-link", "symlink"),
        ("outside-dir", "symlink"),
        ("00-big", "over the cap (64 files or 16 MiB)"),
        ("z63", "over the cap (64 files or 16 MiB)"),
    ] {
        assert!(
            output.contains(&format!("skipped \"ignored/{path}\": {reason}")),
            "{output}"
        );
    }
}

// Windows allows no colon in a file name.
#[cfg(unix)]
#[test]
fn worktree_include_skips_paths_starting_with_a_colon() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_fixture(root);
    install_list(root, "*.txt\nignored/\n");
    fs::write(root.join(".gitignore"), "/ignored/\n/:*.txt\n").unwrap();
    fs::write(root.join(":input.txt"), "not sent").unwrap();
    fs::write(root.join("ignored/:input.txt"), "sent").unwrap();

    let inputs = select(root);
    assert_eq!(
        inputs.paths,
        ["ignored/:input.txt", "ignored/input.txt"],
        "{:?}",
        inputs.report
    );
    assert!(inputs
        .report
        .unwrap()
        .contains(r#"skipped ":input.txt": name starts with ":""#));
}

#[test]
fn worktree_include_rechecks_missing_and_outside_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let gone = root.join("gone");
    fs::write(&gone, "present at selection").unwrap();
    assert_eq!(current_size(&root, Path::new("gone")), Ok(20));
    fs::remove_file(gone).unwrap();
    assert_eq!(current_size(&root, Path::new("gone")), Err("missing"));
    assert_eq!(
        current_size(&root, Path::new("../other")),
        Err("outside the checkout")
    );
}

#[test]
fn worktree_include_resolves_checkout_reached_through_symlinked_parent() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let root = parent.join("repo");
    git_fixture(&root);
    install_list(&root, "ignored/\n");
    let alias = dir.path().join("alias");
    link_dir(&parent, &alias).unwrap();
    let checkout = alias.join("repo");

    let inputs = select(&checkout);
    assert_eq!(inputs.paths, ["ignored/input.txt"], "{:?}", inputs.report);
    assert_eq!(
        inputs.report.as_deref(),
        Some("Read .worktreeinclude.\n  requested for upload: \"ignored/input.txt\"")
    );

    let list_target = dir.path().join("other-list");
    fs::rename(root.join(LIST), &list_target).unwrap();
    link_file(list_target, root.join(LIST)).unwrap();
    let inputs = select(&checkout);
    assert!(inputs.paths.is_empty());
    assert_eq!(
        inputs.report.as_deref(),
        Some("Skipped .worktreeinclude: symlink.")
    );
}

#[tokio::test]
async fn worktree_include_invalid_list_does_not_block_or_send_partial_matches() {
    let dir = tempfile::tempdir().unwrap();
    git_fixture(dir.path());
    install_list(dir.path(), "ignored/\n[bad\n");
    let daemon = runner(Script::Plain, true).await;
    let output = completed(dir.path(), &daemon).await;
    let requests = exec_runs(&daemon);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("ignored_files").is_none(), "{requests:?}");
    assert!(
        output.contains("Rejected .worktreeinclude line 2: \"[bad\""),
        "{output}"
    );
}

#[tokio::test]
async fn worktree_include_absent_list_leaves_run_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    git_fixture(dir.path());
    install_list(dir.path(), "ignored/\n");
    fs::remove_file(dir.path().join(LIST)).unwrap();
    let daemon = runner(Script::Plain, true).await;
    let output = completed(dir.path(), &daemon).await;
    let requests = exec_runs(&daemon);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("ignored_files").is_none(), "{requests:?}");
    assert!(!output.contains(LIST), "{output}");
}

#[tokio::test]
async fn worktree_include_uses_linked_checkout_root_not_repository_or_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let linked = dir.path().join("linked");
    git_fixture(&repo);
    add_git_worktree(&repo, &linked, "linked");
    install_list(&repo, "ignored/repo-only.txt\n");
    fs::write(repo.join("ignored/repo-only.txt"), "other checkout").unwrap();
    install_list(&linked, "ignored/input.txt\n");
    let cwd = linked.join("subdir");
    fs::create_dir(&cwd).unwrap();
    // The cwd even has its own list; only the checkout's list counts.
    install_list(&cwd, "ignored/cwd-only.txt\n");
    fs::write(cwd.join("ignored/cwd-only.txt"), "nested directory").unwrap();
    let daemon = runner(Script::Plain, true).await;
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task = registry
        .spawn_remote(
            launch,
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "printf local-proof",
            crate::bash_background::registry::resolve_posix_shell(),
            "session".into(),
            cwd.clone(),
            Default::default(),
            HardKill::Default,
            None,
            repo.clone(),
            TaskSlot::Foreground,
            true,
            false,
            Some(repo),
        )
        .unwrap();
    let done = terminal(&registry, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    remote_worker_exited(&task).await;
    let requests = exec_runs(&daemon);
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["workspace_key"],
        json!(linked.real_path().unwrap())
    );
    // The request preserves the supplied cwd spelling after checking containment.
    assert_eq!(requests[0]["cwd"], json!(cwd));
    assert_eq!(requests[0]["ignored_files"], json!(["ignored/input.txt"]));
}

#[tokio::test]
async fn worktree_include_runner_refusal_is_final() {
    for reason in [
        "named_ignored_files_disabled",
        "named_ignored_file_rejected",
    ] {
        let dir = tempfile::tempdir().unwrap();
        git_fixture(dir.path());
        install_list(dir.path(), "ignored/\n");
        let daemon = runner(
            Script::GatedPreStartRefusal {
                reason,
                detail: None,
            },
            true,
        )
        .await;
        let registry = registry();
        let mut launch = launch(daemon.connection.clone());
        launch.explicit_runon = true;
        let task = start_with_launch(&registry, dir.path(), launch, HardKill::Default);
        daemon.wait_for_requests("exec.run", 1).await;
        daemon.acceptance_gate.notify_one();
        let done = terminal(&registry, &task).await;
        remote_worker_exited(&task).await;
        let refusal = done.remote_refusal.expect("runner refusal");
        assert!(refusal.message.contains(reason), "{refusal:?}");
        let requests = exec_runs(&daemon);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["ignored_files"], json!(["ignored/input.txt"]));
    }
}

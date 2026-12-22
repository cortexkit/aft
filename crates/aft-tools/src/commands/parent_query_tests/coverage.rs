//! What a search reads: a reply may say it is complete only about folders
//! the index looked at, and it answers only from the bound checkout.

use super::*;

fn grep_in(ctx: &AppContext, pattern: &str, path: &Path) -> Value {
    crate::commands::grep::handle_grep(
        &request(json!({
            "id": "coverage-grep",
            "command": "grep",
            "pattern": pattern,
            "path": path,
            "max_results": 5_000,
        })),
        ctx,
    )
    .data
}

/// One ordinary checkout, its index ready, asked through the grep tool.
/// `prepare` gets the committed repository and returns the session's root.
fn with_ready_checkout(
    prepare: impl FnOnce(&Path) -> PathBuf,
    run: impl FnOnce(&AppContext, &Path),
) {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let repo = base.join("repo");
    let storage = base.join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    init_repo(&repo, "alpha");
    let root = prepare(&repo);
    let ctx = {
        let _git = crate::test_env::hermetic_git_env_guard();
        configure(&root, &storage, false)
    };
    settled(
        || {
            crate::runtime_drain::drain_deferred_configure_maintenance(&ctx);
            grep(&ctx, COMMON)
        },
        |reply| reply["index_status"] == "Ready",
    );
    run(&ctx, &root);
}

#[test]
fn grep_finds_files_in_a_folder_named_like_a_database_side_file() {
    with_ready_checkout(
        |repo| {
            write(repo, "crates/raft-wal/src/lib.rs", "// WAL_FOLDER_TOKEN\n");
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", "wal"]);
            repo.to_path_buf()
        },
        |ctx, root| {
            let whole = grep(ctx, "WAL_FOLDER_TOKEN");
            assert_eq!(matched_files(&whole).len(), 1, "{whole:#}");
            assert_eq!(whole["index_status"], "Ready", "{whole:#}");
            let inside = grep_in(ctx, "WAL_FOLDER_TOKEN", &root.join("crates/raft-wal"));
            assert_eq!(matched_files(&inside).len(), 1, "{inside:#}");
        },
    );
}

#[test]
fn grep_from_a_package_folder_leaves_out_another_branchs_worktree_below_it() {
    with_ready_checkout(
        |repo| {
            write(repo, "package/lib.ts", &format!("// {COMMON}\n"));
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", "package"]);
            git(
                repo,
                &["worktree", "add", "-q", "--detach", "package/review"],
            );
            write(
                repo,
                "package/review/package/lib.ts",
                "// OTHER_BRANCH_TOKEN\n",
            );
            repo.join("package")
        },
        |ctx, root| {
            assert_eq!(matched_files(&grep(ctx, COMMON)).len(), 1);
            let reply = grep(ctx, "OTHER_BRANCH_TOKEN");
            assert!(matched_files(&reply).is_empty(), "{reply:#}");
            // Naming the worktree searches it, or the reply says it did not.
            let named = grep_in(ctx, "OTHER_BRANCH_TOKEN", &root.join("review"));
            assert!(
                !matched_files(&named).is_empty() || named["complete"] == false,
                "{named:#}"
            );
        },
    );
}

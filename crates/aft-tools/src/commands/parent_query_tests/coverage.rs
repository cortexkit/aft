//! What a search reads: a reply may say it is complete only about folders
//! the index looked at, and it answers only from the session's own checkout.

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

/// A parent folder whose one repository, `alpha`, has its index ready.
fn with_ready_parent(prepare: impl FnOnce(&Path), run: impl FnOnce(&AppContext, &Path)) {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let root = base.join("projects");
    let storage = base.join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    init_repo(&root.join("alpha"), "alpha");
    prepare(&root);
    let parent = {
        let _git = crate::test_env::hermetic_git_env_guard();
        configure(&root, &storage, true)
    };
    let _session = parent_session(&parent);
    settled(
        || grep(&parent, COMMON),
        |reply| reply["index_status"] == "Ready" && matched_files(reply).len() == 2,
    );
    run(&parent, &root);
}

const CHECKING: &str =
    "AFT is still checking this path for new repositories, so any in it were not searched yet.";

#[test]
fn a_repository_added_during_the_session_is_named_and_then_searched() {
    with_ready_parent(
        |_| {},
        |parent, root| {
            let alpha = parent.data_children().bound_for_test();
            assert_eq!(alpha.len(), 1);
            let hold = crate::parent_search::hold_discovery_for_test(root);
            let beta = root.join("beta");
            init_repo(&beta, "beta");
            parent.data_note_paths(&[beta.clone(), beta.join("src/lib.rs")]);
            assert!(hold.wait_until_started(DEADLINE));

            let gap = json!({
                "kind": "parent_unchecked_path", "path": "beta", "reason": CHECKING,
            });
            let whole = grep(parent, COMMON);
            assert_eq!(matched_files(&whole).len(), 2, "{whole:#}");
            assert_eq!(whole["complete"], false, "{whole:#}");
            assert_eq!(gaps(&whole), [gap.clone()], "{whole:#}");
            let inside = grep_in(parent, COMMON, &beta);
            assert_eq!(inside["complete"], false, "{inside:#}");
            assert_eq!(inside["index_status"], "Building", "{inside:#}");
            assert_eq!(gaps(&inside), [gap.clone()], "{inside:#}");
            let ranked = search(parent, json!({"pattern": COMMON, "path": "beta"}));
            assert_eq!(ranked.data["complete"], false, "{ranked:?}");
            assert_eq!(gaps(&ranked.data), [gap.clone()], "{ranked:?}");
            let callers = crate::commands::parent_query::route(
                &callgraph_request("callers", "beta/src/lib.rs"),
                parent,
            )
            .unwrap();
            assert_eq!(gaps(&callers.data), [gap], "{callers:?}");

            drop(hold);
            let whole = settled(
                || grep(parent, COMMON),
                |reply| {
                    reply["complete"] == true
                        && reply["index_status"] == "Ready"
                        && matched_files(reply).len() == 4
                },
            );
            assert!(gaps(&whole).is_empty(), "{whole:#}");
            let inside = grep_in(parent, COMMON, &beta);
            assert_eq!(matched_files(&inside).len(), 2, "{inside:#}");
            let bound = parent.data_children().bound_for_test();
            assert!(
                bound
                    .iter()
                    .any(|checkout| Arc::ptr_eq(checkout, &alpha[0])),
                "alpha's checkout was bound again"
            );
        },
    );
}

#[test]
fn a_parent_folder_that_lost_watcher_events_says_so_until_it_looked_again() {
    with_ready_parent(
        |_| {},
        |parent, root| {
            let hold = crate::parent_search::hold_discovery_for_test(root);
            parent.data_rescan();
            assert!(hold.wait_until_started(DEADLINE));
            let whole = grep(parent, COMMON);
            assert_eq!(whole["complete"], false, "{whole:#}");
            assert_eq!(gaps(&whole)[0]["path"], ".", "{whole:#}");
            drop(hold);
            settled(|| grep(parent, COMMON), |reply| reply["complete"] == true);
        },
    );
}

#[test]
fn grep_in_an_outside_folder_past_the_listed_ones_reads_it() {
    with_ready_parent(
        |root| {
            for index in 0..64 {
                write(root, &format!("note-{index:02}.md"), "notes\n");
            }
            write(root, "scripts/run.sh", "# OUTSIDE_TOKEN\n");
        },
        |parent, root| {
            let inside = grep_in(parent, "OUTSIDE_TOKEN", &root.join("scripts"));
            assert_eq!(matched_files(&inside).len(), 1, "{inside:#}");
            assert!(gaps(&inside).is_empty(), "{inside:#}");
        },
    );
}

#[test]
fn a_named_outside_folder_with_a_change_waits_for_the_next_walk() {
    with_ready_parent(
        |root| {
            write(root, "kit/one.md", "# OUTSIDE_TOKEN\n");
            write(root, "other/one.md", "# OUTSIDE_TOKEN\n");
        },
        |parent, root| {
            let hold = crate::parent_search::hold_discovery_for_test(root);
            parent.data_note_paths(&[root.join("kit/new/src/lib.rs")]);
            assert!(hold.wait_until_started(DEADLINE));
            // A new repository can be in `kit`, but not in `other`.
            let kit = grep_in(parent, "OUTSIDE_TOKEN", &root.join("kit"));
            assert_eq!(kit["complete"], false, "{kit:#}");
            assert!(matched_files(&kit).is_empty(), "{kit:#}");
            assert!(
                gaps(&kit).iter().any(|gap| {
                    gap["kind"] == "parent_unchecked_path"
                        && gap["path"].as_str().unwrap().starts_with("kit")
                }),
                "{kit:#}"
            );
            let other = grep_in(parent, "OUTSIDE_TOKEN", &root.join("other"));
            assert_eq!(matched_files(&other).len(), 1, "{other:#}");
            drop(hold);
            settled(
                || grep_in(parent, "OUTSIDE_TOKEN", &root.join("kit")),
                |reply| matched_files(reply).len() == 1 && gaps(reply).is_empty(),
            );
        },
    );
}

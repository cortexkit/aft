use super::*;
use crate::watcher_filter::{run_watcher_thread, WatcherFilterConfig, WatcherThreadHandle};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn watch(
    ctx: &AppContext,
    tx: crossbeam_channel::Sender<WatcherDispatchEvent>,
    root: &Path,
    rule: &Path,
) -> WatcherThreadHandle {
    let config = WatcherFilterConfig::new(root.to_path_buf(), ctx.git_common_dir());
    let matcher = ctx.shared_gitignore();
    let generation = ctx.gitignore_generation();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);
    let extras = vec![rule.to_path_buf()];
    let (ready, opened) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        run_watcher_thread(
            config,
            extras,
            matcher.clone(),
            generation.clone(),
            tx,
            stop,
            |r, e, raw| {
                let backend =
                    crate::watcher_backend::create_project_watcher(r, e, raw, matcher, generation)?;
                ready.send(()).unwrap();
                Ok::<_, notify::Error>(backend)
            },
        );
    });
    opened.recv_timeout(Duration::from_secs(30)).unwrap();
    WatcherThreadHandle::new(shutdown, join)
}

fn removing_the_rule_indexes_the_file(root: &Path, common: &Path, exclude: &Path) {
    std::fs::write(exclude, "hidden.rs\n").unwrap();
    std::fs::write(root.join("hidden.rs"), "fn hidden_marker() {}\n").unwrap();
    std::fs::write(root.join("visible.rs"), "fn visible() {}\n").unwrap();
    let (ctx, tx) = indexed_context(root);
    ctx.set_cache_role(true, Some(common.to_path_buf()));
    ctx.rebuild_gitignore();
    assert!(
        !indexed(&ctx, "hidden.rs"),
        "the initial scan did not read the exclude file"
    );
    assert!(candidates(&ctx, "hidden_marker").is_empty());
    let _watch = watch(&ctx, tx, root, exclude);
    let generation = ctx.gitignore_generation();
    let before = generation.load(Ordering::SeqCst);
    std::fs::write(exclude, "# show everything\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);
        if generation.load(Ordering::SeqCst) != before && !ctx.watcher_query_has_pending_changes() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the ignore change did not settle"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(candidates(&ctx, "hidden_marker"), [b"hidden.rs".to_vec()]);
}

#[test]
fn changing_the_shared_git_exclude_unhides_files_in_a_linked_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("main");
    let root = base.join("linked");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "seed",
            "--allow-empty",
        ],
    );
    git(&repo, &["worktree", "add", "--detach", "../linked"]);
    let common = repo.join(".git");
    removing_the_rule_indexes_the_file(&root, &common, &common.join("info/exclude"));
}

#[test]
fn changing_the_global_git_exclude_unhides_files_without_an_edit() {
    const HOME: &str = "AFT_TEST_GLOBAL_EXCLUDE_HOME";
    if let Some(home) = std::env::var_os(HOME) {
        let home = PathBuf::from(home);
        let root = home.join("project");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        let exclude = home.join("ignores");
        std::fs::write(&exclude, "hidden.rs\n").unwrap();
        assert_eq!(
            ignore::gitignore::gitconfig_excludes_path().as_deref(),
            Some(exclude.as_path())
        );
        removing_the_rule_indexes_the_file(&root, &root.join(".git"), &exclude);
        return;
    }

    // The scanner and watcher both discover Git's global configuration from
    // the environment. Isolate that environment from other test threads.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[core]\nexcludesFile = {}\n",
            home.join("ignores").display()
        ),
    )
    .unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "changing_the_global_git_exclude_unhides_files_without_an_edit",
            "--nocapture",
        ])
        .env(HOME, &home)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("AFT_STORAGE_DIR", home.join("aft"))
        .status()
        .unwrap();
    assert!(child.success(), "the watcher subprocess failed: {child}");
}

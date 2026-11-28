use super::{coauthor, inject};
use crate::config::Config;
use crate::executable_cache::write_executable;
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    path::Path,
    process::Command,
};

const GIT_CO_AUTHOR_LINE_ENV: &str = "AFT_GIT_CO_AUTHOR_LINE";

#[cfg(unix)]
fn run_git(repo: &Path, args: &[&str], environment: &HashMap<String, String>) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .envs(environment)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed: {status}");
}

#[cfg(unix)]
fn initialize_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let environment = HashMap::new();
    run_git(repo, &["init", "--quiet"], &environment);
    run_git(repo, &["config", "user.name", "AFT Test"], &environment);
    run_git(
        repo,
        &["config", "user.email", "aft-test@example.test"],
        &environment,
    );
    fs::write(repo.join("tracked.txt"), "one\n").unwrap();
    run_git(repo, &["add", "tracked.txt"], &environment);
}

#[cfg(unix)]
fn commit_message(repo: &Path) -> String {
    let output = std::process::Command::new("git")
        .args(["cat-file", "commit", "HEAD"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .split_once("\n\n")
        .unwrap()
        .1
        .to_string()
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    crate::executable_cache::write_executable(path, body.as_bytes()).unwrap();
}

#[cfg(unix)]
#[test]
fn auto_hook_is_idempotent_and_chains_default_repository_hook() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let storage = temp.path().join("storage");
    initialize_repo(&repo);
    let local_hook = repo.join(".git/hooks/prepare-commit-msg");
    write_executable(
        &local_hook,
        "#!/bin/sh\nprintf '%s\\n' 'Local-Hook: default' >> \"$1\"\n",
    );

    let mut config = Config::default();
    config.github.shim = false;
    config.git.co_author = "auto".to_string();
    let mut environment = HashMap::new();
    let main = coauthor::scope_fixture(serde_json::json!({"agent_id":"main-agent"}));
    let mut worker = coauthor::scope_fixture(
        serde_json::json!({"on_behalf_of_agent":"delegating-agent","run_id":"test-program"}),
    );
    worker.kind = subc_protocol::scope::ScopeKind::Ephemeral;
    let mut task = coauthor::scope_fixture(serde_json::json!({"agent_id":"worker-agent"}));
    task.kind = subc_protocol::scope::ScopeKind::Worker;
    task.scope_ref = "test-worker".into();
    let sponsoring_head =
        coauthor::scope_fixture(serde_json::json!({"agent_id":"delegating-agent"}));
    coauthor::link_fixture(&mut task, &sponsoring_head);
    coauthor::link_fixture(&mut worker, &task);
    let missing = coauthor::scope_fixture(serde_json::json!({"agent_id":"agent-without-github"}));
    coauthor::with_fixture(
        |id| {
            Ok(match id {
                "main-agent" => Some("Main Bot <main@example.test>".into()),
                "delegating-agent" => Some("Worker Bot <worker@example.test>".into()),
                "agent-without-github" => None,
                _ => panic!("unexpected agent ID {id}"),
            })
        },
        || {
            let _main = coauthor::enter(coauthor::agent_id(&main, None, []));
            inject(&config, &storage, &mut environment, None).unwrap();
            assert_eq!(
                environment[GIT_CO_AUTHOR_LINE_ENV],
                "Main Bot <main@example.test>"
            );
            {
                let _missing = coauthor::enter(coauthor::agent_id(&missing, None, []));
                inject(&config, &storage, &mut environment, None).unwrap();
                assert!(!environment.contains_key(GIT_CO_AUTHOR_LINE_ENV));
            }
            let _worker =
                coauthor::enter(coauthor::agent_id(&worker, Some(&task), [&sponsoring_head]));
            inject(&config, &storage, &mut environment, None).unwrap();
            assert_eq!(
                environment[GIT_CO_AUTHOR_LINE_ENV],
                "Worker Bot <worker@example.test>"
            );
        },
    );
    run_git(
        &repo,
        &["commit", "--quiet", "-m", "mason: joint work"],
        &environment,
    );
    run_git(
        &repo,
        &["commit", "--quiet", "--amend", "--no-edit"],
        &environment,
    );

    let message = commit_message(&repo);
    assert_eq!(message.matches("Co-authored-by:").count(), 1);
    assert!(message.contains("Co-authored-by: Worker Bot <worker@example.test>"));
    assert_eq!(message.matches("Local-Hook: default").count(), 2);
}

//! Repository layout and `core.hooksPath` resolution by the managed Git hook
//! dispatcher. Each scenario compares the hook the dispatcher runs with the
//! answer of the earlier resolver, which asked Git once per configuration
//! scope (`git config --worktree|--local|--global|--system --get`) and took the
//! first non-empty value.

use super::{inject, managed_git_hook_contents};
use crate::config::Config;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A hook with no attribution step, invoked directly with Git's arguments.
const HOOK: &str = "post-checkout";
const HOOK_ARGS: [&str; 3] = ["0000000", "0000000", "1"];
const SCOPES: [&str; 4] = ["--worktree", "--local", "--global", "--system"];

fn git(dir: &Path, args: &[&str], environment: &HashMap<String, String>) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(environment)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn write_executable(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    crate::executable_cache::write_executable(path, body.as_bytes()).unwrap();
}

/// Resolve the real Git once so wrapper scripts can delegate to it.
fn real_git() -> PathBuf {
    let output = Command::new("/bin/sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(output.status.success(), "git is not on PATH: {output:?}");
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

struct Fixture {
    temp: tempfile::TempDir,
    /// Isolated user and system configuration plus AFT's managed hooks path.
    environment: HashMap<String, String>,
    marker: PathBuf,
    managed_hook: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "Pair Agent <pair@example.test>".to_string();
        let mut environment = HashMap::new();
        super::git_hook_version::with_answer(false, || {
            inject(
                &config,
                &temp.path().join("storage"),
                &mut environment,
                None,
            )
            .unwrap();
        });
        let managed = PathBuf::from(&environment["GIT_CONFIG_VALUE_0"]);
        assert_eq!(environment["GIT_CONFIG_KEY_0"], "core.hooksPath");
        let managed_hook = managed.join(HOOK);
        assert_eq!(
            fs::read_to_string(&managed_hook).unwrap(),
            managed_git_hook_contents(HOOK)
        );
        environment.insert(
            "GIT_CONFIG_GLOBAL".into(),
            temp.path().join("global.gitconfig").display().to_string(),
        );
        environment.insert(
            "GIT_CONFIG_SYSTEM".into(),
            temp.path().join("system.gitconfig").display().to_string(),
        );
        environment.insert("PATH".into(), std::env::var("PATH").unwrap());
        let marker = temp.path().join("which-hook-ran");
        Self {
            temp,
            environment,
            marker,
            managed_hook,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// Setup commands run without AFT's injected hooks path.
    fn plain_environment(&self) -> HashMap<String, String> {
        let mut environment = self.environment.clone();
        environment.remove("GIT_CONFIG_COUNT");
        environment.remove("GIT_CONFIG_KEY_0");
        environment.remove("GIT_CONFIG_VALUE_0");
        environment
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        git(dir, args, &self.plain_environment())
    }

    /// A hook directory whose hook records `label` when it runs. The label is
    /// also stored beside the hook so the per-scope answer can be named.
    fn hook_dir(&self, directory: &Path, label: &str) {
        write_executable(
            &directory.join(HOOK),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' '{label}' > '{}'\n",
                self.marker.display()
            ),
        );
        fs::write(directory.join("label"), label).unwrap();
    }

    /// A repository with one commit and a linked worktree, plus a native hook
    /// in the common Git directory.
    fn repository(&self, worktree_config: bool) -> (PathBuf, PathBuf) {
        self.repository_at(&self.path("repo"), &self.path("linked"), worktree_config)
    }

    /// Like `repository`, with the main checkout and the linked worktree at
    /// the given paths.
    fn repository_at(
        &self,
        repo: &Path,
        worktree: &Path,
        worktree_config: bool,
    ) -> (PathBuf, PathBuf) {
        let (repo, worktree) = (repo.to_path_buf(), worktree.to_path_buf());
        fs::create_dir_all(&repo).unwrap();
        self.git(&repo, &["init", "--quiet"]);
        self.git(
            &repo,
            &[
                "-c",
                "user.name=AFT Test",
                "-c",
                "user.email=aft-test@example.test",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        if worktree_config {
            self.git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        }
        self.git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                worktree.to_str().unwrap(),
                "-b",
                "linked",
            ],
        );
        self.hook_dir(&repo.join(".git/hooks"), "native");
        (repo, worktree)
    }

    fn set(&self, dir: &Path, args: &[&str]) {
        let mut command = vec!["config"];
        command.extend_from_slice(args);
        self.git(dir, &command);
    }

    /// The hooks directory the per-scope resolver selected from `dir`.
    fn per_scope_selection(&self, dir: &Path) -> Option<String> {
        SCOPES.iter().find_map(|scope| {
            let output = Command::new("git")
                .args(["config", scope, "--get", "core.hooksPath"])
                .current_dir(dir)
                .envs(&self.environment)
                .output()
                .unwrap();
            let value = String::from_utf8(output.stdout).unwrap();
            let value = value.trim_end_matches('\n');
            (!value.is_empty()).then(|| value.to_string())
        })
    }

    /// Label of the hook the per-scope resolver would have run from `dir`:
    /// the configured directory's hook, otherwise the native one.
    fn per_scope_label(&self, dir: &Path, native_dir: &Path) -> String {
        let directory = match self.per_scope_selection(dir) {
            Some(configured) if Path::new(&configured).is_absolute() => PathBuf::from(configured),
            Some(configured) => dir.join(configured),
            None => native_dir.to_path_buf(),
        };
        if !directory.join(HOOK).exists() {
            return "none".into();
        }
        fs::read_to_string(directory.join("label")).unwrap()
    }

    fn dispatch_with(&self, dir: &Path, environment: &HashMap<String, String>) -> String {
        let _ = fs::remove_file(&self.marker);
        let output = Command::new(&self.managed_hook)
            .args(HOOK_ARGS)
            .current_dir(dir)
            .envs(environment)
            .output()
            .unwrap();
        assert!(output.status.success(), "dispatcher failed: {output:?}");
        match fs::read_to_string(&self.marker) {
            Ok(label) => label.trim_end().to_string(),
            Err(_) => "none".into(),
        }
    }

    /// Label of the hook the dispatcher runs from `dir`.
    fn dispatch(&self, dir: &Path) -> String {
        self.dispatch_with(dir, &self.environment)
    }
}

/// How one scenario configures `core.hooksPath` before the dispatch.
#[derive(Clone, Copy)]
enum Setting {
    System(&'static str),
    Global(&'static str),
    Local(&'static str),
    LocalAdd(&'static str),
    Worktree(&'static str),
    /// Writes the linked worktree's config.worktree file directly, so it exists
    /// even when extensions.worktreeConfig is off and Git ignores it.
    WorktreeFile(&'static str),
}

fn apply(fixture: &Fixture, repo: &Path, worktree: &Path, setting: Setting) {
    let hooks_value = |label: &str| -> String {
        if label.is_empty() {
            return String::new();
        }
        let directory = fixture.path(&format!("hooks-{label}"));
        fixture.hook_dir(&directory, label);
        directory.display().to_string()
    };
    match setting {
        Setting::System(label) => fixture.set(
            repo,
            &[
                "--file",
                fixture.path("system.gitconfig").to_str().unwrap(),
                "core.hooksPath",
                &hooks_value(label),
            ],
        ),
        Setting::Global(label) => fixture.set(
            repo,
            &[
                "--file",
                fixture.path("global.gitconfig").to_str().unwrap(),
                "core.hooksPath",
                &hooks_value(label),
            ],
        ),
        Setting::Local(label) => {
            fixture.set(repo, &["--local", "core.hooksPath", &hooks_value(label)])
        }
        Setting::LocalAdd(label) => fixture.set(
            repo,
            &["--local", "--add", "core.hooksPath", &hooks_value(label)],
        ),
        Setting::Worktree(label) => fixture.set(
            worktree,
            &["--worktree", "core.hooksPath", &hooks_value(label)],
        ),
        Setting::WorktreeFile(label) => fixture.set(
            repo,
            &[
                "--file",
                repo.join(".git/worktrees/linked/config.worktree")
                    .to_str()
                    .unwrap(),
                "core.hooksPath",
                &hooks_value(label),
            ],
        ),
    }
}

#[test]
fn git_hook_resolver_matches_per_scope_selection_at_every_scope() {
    use Setting::*;
    // (name, extensions.worktreeConfig, settings, hook expected in the linked worktree)
    let scenarios: &[(&str, bool, &[Setting], &str)] = &[
        ("nothing configured", true, &[], "native"),
        ("system only", true, &[System("system")], "system"),
        (
            "global beats system",
            true,
            &[System("system"), Global("global")],
            "global",
        ),
        (
            "local beats global",
            true,
            &[System("system"), Global("global"), Local("local")],
            "local",
        ),
        (
            "worktree beats local",
            true,
            &[Global("global"), Local("local"), Worktree("worktree")],
            "worktree",
        ),
        (
            "last value in a scope wins",
            true,
            &[Global("global"), Local("stale"), LocalAdd("local")],
            "local",
        ),
        (
            "empty local value counts as unset",
            true,
            &[Global("global"), Local("")],
            "global",
        ),
        (
            "empty worktree value counts as unset",
            true,
            &[Local("local"), Worktree("")],
            "local",
        ),
        (
            "config.worktree is ignored without worktreeConfig",
            false,
            &[Global("global"), WorktreeFile("worktree")],
            "global",
        ),
        (
            "local applies without worktreeConfig",
            false,
            &[Global("global"), Local("local"), WorktreeFile("worktree")],
            "local",
        ),
        (
            "configured directory without the hook runs nothing",
            true,
            &[Local("empty")],
            "none",
        ),
    ];
    for (name, worktree_config, settings, expected) in scenarios {
        let fixture = Fixture::new();
        let (repo, worktree) = fixture.repository(*worktree_config);
        for setting in *settings {
            apply(&fixture, &repo, &worktree, *setting);
        }
        if *expected == "none" {
            // A configured directory that lacks the hook.
            let empty = fixture.path("hooks-empty");
            fs::remove_file(empty.join(HOOK)).unwrap();
        }
        let native = repo.join(".git/hooks");
        for (location, dir) in [("linked worktree", &worktree), ("main checkout", &repo)] {
            let before = fixture.per_scope_label(dir, &native);
            let after = fixture.dispatch(dir);
            assert_eq!(after, before, "{name}: {location}");
            if location == "linked worktree" {
                assert_eq!(after, *expected, "{name}: {location}");
            }
        }
    }
}

#[test]
fn git_hook_resolver_ignores_command_scope_hooks_paths() {
    let fixture = Fixture::new();
    let (_repo, worktree) = fixture.repository(true);
    let command_hooks = fixture.path("hooks-command");
    fixture.hook_dir(&command_hooks, "command");
    // AFT's own entry is command scope; so is any later `-c`-style entry. Git
    // lets the last one win, which here is not the managed dispatcher.
    let mut environment = fixture.environment.clone();
    environment.insert("GIT_CONFIG_COUNT".into(), "2".into());
    environment.insert("GIT_CONFIG_KEY_1".into(), "core.hooksPath".into());
    environment.insert(
        "GIT_CONFIG_VALUE_1".into(),
        command_hooks.display().to_string(),
    );
    assert_eq!(fixture.dispatch_with(&worktree, &environment), "native");
    assert_eq!(fixture.dispatch(&worktree), "native");
}

#[test]
fn git_hook_resolver_resolves_relative_paths_against_the_work_tree() {
    let fixture = Fixture::new();
    let (repo, worktree) = fixture.repository(true);
    fixture.hook_dir(&worktree.join("policy"), "relative");
    fixture.set(&repo, &["--local", "core.hooksPath", "policy"]);
    let native = repo.join(".git/hooks");
    assert_eq!(fixture.per_scope_label(&worktree, &native), "relative");
    assert_eq!(fixture.dispatch(&worktree), "relative");
}

#[test]
fn git_hook_resolver_handles_bare_repositories() {
    let fixture = Fixture::new();
    let bare = fixture.path("bare.git");
    fs::create_dir_all(&bare).unwrap();
    fixture.git(&bare, &["init", "--quiet", "--bare"]);
    fixture.hook_dir(&bare.join("hooks"), "native");
    assert_eq!(fixture.dispatch(&bare), "native");

    // A relative hooks path in a bare repository is taken from the Git
    // directory, which stands in for the missing work tree.
    fixture.hook_dir(&bare.join("policy"), "relative");
    fixture.set(&bare, &["--local", "core.hooksPath", "policy"]);
    let native = bare.join("hooks");
    assert_eq!(fixture.per_scope_label(&bare, &native), "relative");
    assert_eq!(fixture.dispatch(&bare), "relative");
}

/// Run the dispatcher with a `git` wrapper that logs each invocation, and
/// optionally rejects `--show-scope` the way Git before 2.26 does.
fn logged_git_calls(
    fixture: &Fixture,
    dir: &Path,
    reject_show_scope: bool,
) -> (String, Vec<String>) {
    let bin = fixture.path("bin");
    let log = fixture.path("git-calls");
    let _ = fs::remove_file(&log);
    let reject = if reject_show_scope {
        "for argument; do\n  if [ \"$argument\" = --show-scope ]; then\n    printf '%s\\n' \"error: unknown option \\`show-scope'\" >&2\n    exit 129\n  fi\ndone\n"
    } else {
        ""
    };
    write_executable(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{reject}exec '{}' \"$@\"\n",
            log.display(),
            real_git().display()
        ),
    );
    let mut environment = fixture.environment.clone();
    environment.insert(
        "PATH".into(),
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    );
    let label = fixture.dispatch_with(dir, &environment);
    let calls = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (label, calls)
}

#[test]
fn git_hook_resolver_uses_one_layout_call_and_one_config_call() {
    let fixture = Fixture::new();
    let (repo, worktree) = fixture.repository(true);
    apply(&fixture, &repo, &worktree, Setting::Local("local"));
    let (label, calls) = logged_git_calls(&fixture, &worktree, false);
    assert_eq!(label, "local");
    assert_eq!(
        calls,
        [
            "rev-parse --show-toplevel --absolute-git-dir --git-common-dir",
            "config --no-includes --show-scope --get-all core.hooksPath",
        ]
    );

    // Without a configured path the native hook needs no further Git call.
    fixture.set(&repo, &["--local", "--unset", "core.hooksPath"]);
    let (label, calls) = logged_git_calls(&fixture, &worktree, false);
    assert_eq!(label, "native");
    assert_eq!(calls.len(), 2, "{calls:?}");
}

#[test]
fn git_hook_resolver_falls_back_to_per_scope_queries_without_show_scope() {
    let fixture = Fixture::new();
    let (repo, worktree) = fixture.repository(true);
    for setting in [
        Setting::Global("global"),
        Setting::Local("local"),
        Setting::Worktree("worktree"),
    ] {
        apply(&fixture, &repo, &worktree, setting);
    }
    let (label, calls) = logged_git_calls(&fixture, &worktree, true);
    assert_eq!(label, "worktree");
    assert_eq!(
        calls,
        [
            "rev-parse --show-toplevel --absolute-git-dir --git-common-dir",
            "config --no-includes --show-scope --get-all core.hooksPath",
            "config --worktree --get core.hooksPath",
        ]
    );

    fixture.set(&worktree, &["--worktree", "--unset", "core.hooksPath"]);
    fixture.set(&repo, &["--local", "--unset", "core.hooksPath"]);
    let (label, calls) = logged_git_calls(&fixture, &worktree, true);
    assert_eq!(label, "global");
    assert_eq!(calls.len(), 5, "{calls:?}");
}

const LAYOUT_CALL: &str = "rev-parse --show-toplevel --absolute-git-dir --git-common-dir";
const CONFIG_CALL: &str = "config --no-includes --show-scope --get-all core.hooksPath";

#[test]
fn git_hook_resolver_reads_checkout_paths_containing_newlines() {
    // Git prints paths verbatim, one per line, so a newline in the checkout
    // path adds a line to the layout query. The dispatcher then asks for each
    // path in a separate query, so every path is read whole.
    let fixture = Fixture::new();
    let parent = fixture.path("check\nout");
    let (repo, worktree) =
        fixture.repository_at(&parent.join("repo"), &parent.join("linked"), true);
    let native = repo.join(".git/hooks");
    for dir in [&worktree, &repo] {
        assert_eq!(fixture.per_scope_label(dir, &native), "native");
        let (label, calls) = logged_git_calls(&fixture, dir, false);
        assert_eq!(label, "native", "{dir:?}");
        assert_eq!(
            calls,
            [
                LAYOUT_CALL,
                "rev-parse --show-toplevel",
                CONFIG_CALL,
                "rev-parse --git-common-dir",
            ],
            "{dir:?}"
        );
    }

    // A relative hooks path is taken from the whole work-tree path.
    fixture.hook_dir(&worktree.join("policy"), "relative-linked");
    fixture.hook_dir(&repo.join("policy"), "relative-main");
    fixture.set(&repo, &["--local", "core.hooksPath", "policy"]);
    for (dir, expected) in [(&worktree, "relative-linked"), (&repo, "relative-main")] {
        assert_eq!(fixture.per_scope_label(dir, &native), expected);
        assert_eq!(fixture.dispatch(dir), expected, "{dir:?}");
    }
}

#[test]
fn git_hook_resolver_reads_hooks_paths_containing_newlines() {
    // Git prints config values verbatim, so a newline in core.hooksPath splits
    // its record across lines. The dispatcher then queries each scope on its
    // own instead of running the hook from the value's first line.
    let fixture = Fixture::new();
    let (repo, worktree) = fixture.repository(true);
    let native = repo.join(".git/hooks");
    apply(&fixture, &repo, &worktree, Setting::Global("global"));
    let policy = fixture.path("policy\nhooks");
    fixture.hook_dir(&policy, "newline");
    fixture.hook_dir(&fixture.path("policy"), "first-line-only");
    fixture.set(
        &repo,
        &["--local", "core.hooksPath", policy.to_str().unwrap()],
    );
    assert_eq!(fixture.per_scope_label(&worktree, &native), "newline");
    let (label, calls) = logged_git_calls(&fixture, &worktree, false);
    assert_eq!(label, "newline");
    assert_eq!(
        calls,
        [
            LAYOUT_CALL,
            CONFIG_CALL,
            "config --worktree --get core.hooksPath",
            "config --local --get core.hooksPath",
        ]
    );
}

#[test]
fn git_hook_resolver_rejects_records_out_of_scope_order() {
    // A value whose second line looks like a system-scope record cannot be a
    // real record: Git reads system configuration before local configuration.
    let fixture = Fixture::new();
    let (repo, worktree) = fixture.repository(true);
    let native = repo.join(".git/hooks");
    let temp = fixture.temp.path().display().to_string();
    let policy = PathBuf::from(format!("{temp}/policy\nsystem\t{temp}/decoy"));
    fixture.hook_dir(&policy, "whole-value");
    fixture.hook_dir(&fixture.path("decoy"), "decoy");
    fixture.set(
        &repo,
        &["--local", "core.hooksPath", policy.to_str().unwrap()],
    );
    assert_eq!(fixture.per_scope_label(&worktree, &native), "whole-value");
    assert_eq!(fixture.dispatch(&worktree), "whole-value");
}

use super::*;

const CO_AUTHOR: &str = "Pair Agent <pair@example.test>";

fn git_path() -> PathBuf {
    std::env::var_os("AFT_TEST_CONFIGURED_HOOK_GIT")
        .map(PathBuf::from)
        .or_else(|| crate::effective_path::which("git").ok())
        .expect("Git on the test machine")
}

struct Repo {
    temp: tempfile::TempDir,
    root: PathBuf,
    git: PathBuf,
    plain: HashMap<String, String>,
    governed: HashMap<String, String>,
}

impl Repo {
    fn new(configured: bool) -> Option<Self> {
        let git = git_path();
        let version = Command::new(&git).arg("--version").output().unwrap();
        assert!(version.status.success());
        if configured && !git_hook_version::supports_version(&version.stdout) {
            eprintln!(
                "skipping configured-hook fixture: {} does not support configured hooks",
                String::from_utf8_lossy(&version.stdout).trim()
            );
            return None;
        }
        eprintln!(
            "testing Git {} mode with {}",
            if configured {
                "configured-hook"
            } else {
                "dispatcher"
            },
            String::from_utf8_lossy(&version.stdout).trim()
        );
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let plain = HashMap::from([
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                temp.path().join("no-global-config").display().to_string(),
            ),
            ("GIT_CONFIG_COUNT".into(), "0".into()),
            ("GIT_EDITOR".into(), "true".into()),
            // The legacy resolver calls git through PATH.
            (
                "PATH".into(),
                std::env::join_paths(std::iter::once(git.parent().unwrap().to_path_buf()).chain(
                    std::env::split_paths(crate::effective_path::effective_path()),
                ))
                .unwrap()
                .into_string()
                .unwrap(),
            ),
        ]);
        let mut governed = plain.clone();
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = CO_AUTHOR.into();
        git_hook_version::with_answer(configured, || {
            inject(&config, &temp.path().join("storage"), &mut governed, None).unwrap();
        });
        if configured {
            assert_eq!(governed["GIT_CONFIG_KEY_0"], CONFIGURED_HOOK_EVENT);
            assert_eq!(governed["GIT_CONFIG_KEY_1"], CONFIGURED_HOOK_COMMAND);
            // Exercise the same installer and command builder on a path that
            // needs shell quoting, independently of the test machine's HOME.
            let directory = temp.path().join("Git's äußere Hooks");
            ensure_configured_git_hook(&directory).unwrap();
            governed.insert(
                "GIT_CONFIG_VALUE_1".into(),
                configured_hook_command(&directory).unwrap(),
            );
        } else {
            assert_eq!(governed["GIT_CONFIG_KEY_0"], HOOKS_PATH_KEY);
        }
        let repo = Self {
            temp,
            root,
            git,
            plain,
            governed,
        };
        repo.setup(&["init", "--quiet", "-b", "main"]);
        repo.setup(&["config", "user.name", "Git Hooks Test"]);
        repo.setup(&["config", "user.email", "hooks@example.test"]);
        repo.setup(&["commit", "--quiet", "--allow-empty", "-m", "initial"]);
        Some(repo)
    }

    fn run(&self, dir: &Path, args: &[&str], environment: &HashMap<String, String>) -> String {
        let output = Command::new(&self.git)
            .current_dir(dir)
            .args(args)
            .env_remove("GIT_CONFIG_PARAMETERS")
            .envs(environment)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn setup(&self, args: &[&str]) -> String {
        self.run(&self.root, args, &self.plain)
    }

    fn git(&self, args: &[&str]) -> String {
        self.run(&self.root, args, &self.governed)
    }

    fn assert_trailer(&self, dir: &Path) {
        let message = self.run(dir, &["log", "-1", "--format=%B"], &self.plain);
        assert_eq!(
            message
                .lines()
                .filter(|line| line.starts_with("Co-authored-by:"))
                .collect::<Vec<_>>(),
            [format!("Co-authored-by: {CO_AUTHOR}")]
        );
    }
}

#[test]
fn git_hooks_keep_attribution_through_commit_amend_merge_and_rebase() {
    for configured in [false, true] {
        let Some(repo) = Repo::new(configured) else {
            continue;
        };
        fs::write(repo.root.join("governed"), "governed\n").unwrap();
        repo.git(&["add", "governed"]);
        repo.git(&["commit", "--quiet", "--no-verify", "-m", "governed"]);
        repo.assert_trailer(&repo.root);
        repo.git(&["commit", "--quiet", "--amend", "--no-edit"]);
        repo.assert_trailer(&repo.root);

        repo.setup(&["checkout", "--quiet", "-b", "topic"]);
        fs::write(repo.root.join("topic"), "topic\n").unwrap();
        repo.git(&["add", "topic"]);
        repo.git(&["commit", "--quiet", "-m", "topic"]);
        repo.setup(&["checkout", "--quiet", "main"]);
        repo.setup(&["commit", "--quiet", "--allow-empty", "-m", "advance main"]);
        repo.setup(&["checkout", "--quiet", "topic"]);
        repo.git(&["rebase", "--quiet", "main"]);
        repo.assert_trailer(&repo.root);
        repo.setup(&["checkout", "--quiet", "main"]);
        repo.git(&[
            "merge",
            "--quiet",
            "--no-ff",
            "-m",
            "merge subject",
            "topic",
        ]);
        repo.assert_trailer(&repo.root);

        repo.git(&[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "overridden directory",
        ]);
        assert_eq!(
            repo.setup(&["log", "-1", "--format=%B"])
                .contains("Co-authored-by:"),
            configured
        );
    }
}

#[test]
fn git_hooks_run_directory_hooks_once_in_a_linked_worktree() {
    for configured in [false, true] {
        let Some(repo) = Repo::new(configured) else {
            continue;
        };
        let worktree = repo.temp.path().join("linked");
        let hooks = repo.temp.path().join("eigene Haken");
        let log = repo.temp.path().join("hook calls");
        fs::create_dir(&hooks).unwrap();
        repo.setup(&["config", "extensions.worktreeConfig", "true"]);
        repo.setup(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            worktree.to_str().unwrap(),
        ]);
        // The worktree override must win over the common repository setting.
        repo.setup(&["config", "core.hooksPath", "/dev/null"]);
        repo.run(
            &worktree,
            &[
                "config",
                "--worktree",
                "core.hooksPath",
                hooks.to_str().unwrap(),
            ],
            &repo.plain,
        );
        for (hook, body) in [
            ("pre-commit", "printf 'pre-commit\\n'"),
            ("prepare-commit-msg", "if [ \"${CHECK_TRAILER:-}\" = yes ]; then grep -q '^Co-authored-by: Pair Agent <pair@example.test>$' \"$1\" || exit 11; fi\nprintf 'prepare-commit-msg\\n'"),
            ("reference-transaction", "printf 'reference-transaction:%s\\n' \"$1\""),
        ] {
            write_hook_if_changed(&hooks.join(hook), format!("#!/bin/sh\nexec >>\"$HOOK_LOG\"\n{body}\n").as_bytes()).unwrap();
        }
        let mut plain = repo.plain.clone();
        plain.insert("HOOK_LOG".into(), log.display().to_string());
        let args = ["commit", "--quiet", "--allow-empty", "-m", "linked commit"];
        repo.run(&worktree, &args, &plain);
        let native_calls = fs::read_to_string(&log).unwrap();
        // Git versions differ in the phases that they report for one transaction.
        assert!(native_calls.starts_with("pre-commit\nprepare-commit-msg\nreference-transaction:"));
        assert!(native_calls.contains("reference-transaction:prepared\n"));
        assert!(native_calls.contains("reference-transaction:committed\n"));
        fs::remove_file(&log).unwrap();
        let mut environment = repo.governed.clone();
        environment.insert("HOOK_LOG".into(), log.display().to_string());
        environment.insert("CHECK_TRAILER".into(), "yes".into());
        repo.run(&worktree, &args, &environment);
        repo.assert_trailer(&worktree);
        // A linked worktree may have more than one ref transaction per commit.
        // The governed run must not add another hook invocation to any phase.
        assert_eq!(fs::read_to_string(log).unwrap(), native_calls);
    }
}

#[test]
fn git_hooks_worktree_add_stops_spawning_legacy_resolver_processes() {
    let mut counts = Vec::new();
    for configured in [false, true] {
        let Some(repo) = Repo::new(configured) else {
            return;
        };
        let worktree = repo.temp.path().join("linked");
        let trace = repo.temp.path().join("trace.jsonl");
        let mut environment = repo.governed.clone();
        environment.insert("GIT_TRACE2_EVENT".into(), trace.display().to_string());
        repo.run(
            &repo.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "linked",
                worktree.to_str().unwrap(),
            ],
            &environment,
        );
        let events: Vec<serde_json::Value> = fs::read_to_string(trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Git emits a start event in each resolver subprocess and a child-start
        // in the parent when it launches a hook. Don't count ordinary Git child
        // starts too, since some Git-to-Git spawns already have both events.
        let resolver_processes = events
            .iter()
            .filter(|event| {
                event["event"] == "start"
                    && matches!(event["argv"][1].as_str(), Some("rev-parse" | "config"))
            })
            .count();
        let hook_processes = events
            .iter()
            .filter(|event| event["event"] == "child_start" && event["child_class"] == "hook")
            .count();
        eprintln!("worktree add (configured={configured}): {resolver_processes} resolver Git processes, {hook_processes} hook starts (not counting shell utilities)");
        counts.push((resolver_processes, hook_processes));
    }
    assert!(
        counts[0].0 > 0 && counts[0].1 > 0,
        "legacy mode did not exercise the dispatch chain: {counts:?}"
    );
    assert_eq!(
        counts[1],
        (0, 0),
        "native Git interposed on a hook-free worktree add"
    );
}

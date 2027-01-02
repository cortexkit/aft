use super::*;

#[cfg(windows)]
#[test]
fn network_path_is_refused_without_opening_it() {
    let result = read(Path::new(r"\\example.invalid\share\project"));
    assert_eq!(result.state, State::Unreadable(Reason::NetworkFolder));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::process::Command;

    struct Repo {
        scratch: tempfile::TempDir,
        home: PathBuf,
        path: PathBuf,
    }

    impl Repo {
        fn new() -> Self {
            let scratch = tempfile::tempdir().unwrap();
            let home = scratch.path().join("home");
            let path = scratch.path().join("repo");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&path).unwrap();
            Self {
                scratch,
                home,
                path,
            }
        }

        fn git(&self, args: &[&str]) -> GitOutput {
            let mut command = Command::new("git");
            command
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", &self.home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("LC_ALL", "C")
                .args([
                    "-c",
                    "user.name=Example",
                    "-c",
                    "user.email=example@example.test",
                ])
                .current_dir(&self.path)
                .args(args);
            let output = command.output().unwrap();
            GitOutput {
                status: output.status,
                stdout: output.stdout,
                stderr: output.stderr,
            }
        }

        fn must_git(&self, args: &[&str]) -> Vec<u8> {
            let output = self.git(args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        fn start(&self, branch: &str) {
            self.must_git(&["init", "--initial-branch", branch]);
        }

        fn commit(&self) {
            self.must_git(&["commit", "--allow-empty", "-m", "initial"]);
        }

        fn read(&self, path: &Path) -> Reading {
            self.read_with(path, &[])
        }

        fn read_with(&self, path: &Path, env: &[(&str, &OsStr)]) -> Reading {
            let mut vars = vec![
                ("HOME", self.home.as_os_str()),
                ("XDG_CONFIG_HOME", self.home.as_os_str()),
                ("GIT_CONFIG_NOSYSTEM", OsStr::new("1")),
            ];
            vars.extend_from_slice(env);
            crate::git_probe::with_child_env_for_test(&vars, || read(path))
        }

        fn wrapper(&self, code: &[u8]) -> PathBuf {
            let bin = self.scratch.path().join("bin");
            fs::create_dir(&bin).unwrap();
            crate::executable_cache::write_executable(&bin.join("git"), code).unwrap();
            bin
        }
    }

    fn branch(name: &str, usual: Option<&str>, changed: Option<usize>) -> State {
        State::Repository {
            head: Head::Branch(name.to_owned()),
            usual_branch: usual.map(str::to_owned),
            changed_files: changed,
        }
    }

    #[test]
    fn folders_without_a_checkout_and_git_failures_have_distinct_reasons() {
        let repo = Repo::new();
        assert_eq!(repo.read(&repo.path).state, State::NoRepository);
        assert_eq!(
            repo.read(&repo.path.join("missing")).state,
            State::Unreadable(Reason::Missing)
        );
        let file = repo.path.join("file");
        fs::write(&file, "content").unwrap();
        assert_eq!(
            repo.read(&file).state,
            State::Unreadable(Reason::NotAFolder)
        );
        let no_git = repo.scratch.path().join("empty-path");
        fs::create_dir(&no_git).unwrap();
        assert_eq!(
            repo.read_with(&repo.path, &[("PATH", no_git.as_os_str())])
                .state,
            State::Unreadable(Reason::GitMissing)
        );
        repo.start("main");
        fs::write(repo.path.join(".git/config"), "not valid config").unwrap();
        assert_eq!(
            repo.read(&repo.path).state,
            State::Unreadable(Reason::GitFailed)
        );
    }

    #[test]
    fn permission_denied_is_not_reported_as_missing() {
        use std::os::unix::fs::PermissionsExt;
        let repo = Repo::new();
        fs::set_permissions(&repo.path, fs::Permissions::from_mode(0o000)).unwrap();
        let actually_denied = fs::read_dir(&repo.path).is_err();
        let answer = repo.read(&repo.path).state;
        fs::set_permissions(&repo.path, fs::Permissions::from_mode(0o700)).unwrap();
        if actually_denied {
            assert_eq!(answer, State::Unreadable(Reason::NoAccess));
        }
    }

    #[test]
    fn unborn_nested_and_detached_checkouts() {
        let repo = Repo::new();
        repo.start("main");
        assert_eq!(repo.read(&repo.path).state, branch("main", None, Some(0)));
        repo.commit();
        let subdir = repo.path.join("nested");
        fs::create_dir(&subdir).unwrap();
        for name in ["one", "two"] {
            fs::write(subdir.join(name), "content").unwrap();
        }
        assert_eq!(
            repo.read(&subdir).state,
            branch("main", Some("main"), Some(1))
        );
        let hash = repo.must_git(&["rev-parse", "HEAD"]);
        repo.must_git(&["switch", "--detach"]);
        assert_eq!(
            repo.read(&repo.path).state,
            State::Repository {
                head: Head::Commit(std::str::from_utf8(&hash[..12]).unwrap().into()),
                usual_branch: Some("main".into()),
                changed_files: Some(1),
            }
        );
    }

    #[test]
    fn usual_branch_prefers_tracking_remote_then_origin_then_only_remote_then_local() {
        let repo = Repo::new();
        repo.start("topic");
        repo.commit();
        assert_eq!(repo.read(&repo.path).state, branch("topic", None, Some(0)));
        repo.must_git(&["branch", "master"]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("topic", Some("master"), Some(0))
        );
        repo.must_git(&["branch", "main"]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("topic", Some("main"), Some(0))
        );
        for (remote, default) in [("upstream", "release/stable"), ("origin", "trunk")] {
            repo.must_git(&["remote", "add", remote, "https://example.invalid/repo"]);
            repo.must_git(&[
                "update-ref",
                &format!("refs/remotes/{remote}/{default}"),
                "HEAD",
            ]);
            repo.must_git(&[
                "symbolic-ref",
                &format!("refs/remotes/{remote}/HEAD"),
                &format!("refs/remotes/{remote}/{default}"),
            ]);
            assert_eq!(
                repo.read(&repo.path).state,
                branch("topic", Some(default), Some(0))
            );
        }
        repo.must_git(&[
            "branch",
            "--set-upstream-to=upstream/release/stable",
            "topic",
        ]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("topic", Some("release/stable"), Some(0))
        );
    }

    #[test]
    fn linked_worktree_has_its_own_head_index_and_the_shared_branch_ref() {
        let repo = Repo::new();
        repo.start("main");
        repo.commit();
        let linked = repo.scratch.path().join("linked");
        repo.must_git(&[
            "worktree",
            "add",
            "-b",
            "topic/linked",
            linked.to_str().unwrap(),
        ]);
        let reading = repo.read(&linked);
        assert_eq!(reading.state, branch("topic/linked", Some("main"), Some(0)));
        let watch = reading.watch.unwrap();
        assert!(!watch.changed());
        repo.must_git(&[
            "-C",
            linked.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "new commit",
        ]);
        assert!(watch.changed());
    }

    #[test]
    fn reftable_worktree_uses_git_head_and_watches_both_tables() {
        let repo = Repo::new();
        let init = repo.git(&["init", "--ref-format=reftable", "--initial-branch=main"]);
        if !init.status.success()
            && String::from_utf8_lossy(&init.stderr).contains("unknown option")
        {
            // Git before 2.45 cannot make a reftable repository.
            return;
        }
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        repo.commit();
        let linked = repo.scratch.path().join("linked");
        repo.must_git(&["worktree", "add", "-b", "topic", linked.to_str().unwrap()]);
        let reading = repo.read(&linked);
        assert_eq!(reading.state, branch("topic", Some("main"), Some(0)));
        let watch = reading.watch.unwrap();
        repo.must_git(&["-C", linked.to_str().unwrap(), "switch", "-c", "next"]);
        assert!(watch.changed());
        let reading = repo.read(&linked);
        assert_eq!(reading.state, branch("next", Some("main"), Some(0)));
        let watch = reading.watch.unwrap();
        repo.must_git(&[
            "-C",
            linked.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "next commit",
        ]);
        assert!(watch.changed());
    }

    #[test]
    fn folder_read_starts_neither_the_fsmonitor_nor_repository_hooks() {
        let repo = Repo::new();
        repo.start("main");
        repo.commit();
        let hook = b"#!/bin/sh\n: > called-by-git\n";
        let hooks = repo.path.join(".git/hooks");
        crate::executable_cache::write_executable(&hooks.join("post-index-change"), hook).unwrap();
        let monitor = repo.path.join(".git/monitor");
        crate::executable_cache::write_executable(&monitor, hook).unwrap();
        repo.must_git(&["config", "core.fsmonitor", monitor.to_str().unwrap()]);
        repo.must_git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
        fs::write(repo.path.join("untracked"), "file").unwrap();
        assert_eq!(
            repo.read(&repo.path).state,
            branch("main", Some("main"), Some(1))
        );
        assert!(!repo.path.join("called-by-git").exists());
    }

    fn filter_fixture() -> Repo {
        let repo = Repo::new();
        repo.start("main");
        fs::write(repo.path.join(".gitattributes"), "tracked filter=marker\n").unwrap();
        fs::write(repo.path.join("tracked"), "original\n").unwrap();
        repo.must_git(&["add", "."]);
        repo.commit();
        // Keep the size so Git checks the clean-filtered content instead of
        // detecting the edit from the file length alone.
        fs::write(repo.path.join("tracked"), "changed!\n").unwrap();
        repo
    }

    #[test]
    fn local_clean_filter_even_in_an_include_prevents_status() {
        let repo = filter_fixture();
        let filter = "touch .git/invoked-filter; cat";
        repo.must_git(&["config", "filter.marker.clean", filter]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("main", Some("main"), None)
        );
        assert!(!repo.path.join(".git/invoked-filter").exists());
        repo.must_git(&["config", "--unset", "filter.marker.clean"]);
        fs::write(
            repo.path.join(".git/extra"),
            format!("[filter \"marker\"]\nclean = \"{filter}\"\n"),
        )
        .unwrap();
        repo.must_git(&["config", "include.path", "extra"]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("main", Some("main"), None)
        );
        assert!(!repo.path.join(".git/invoked-filter").exists());
    }

    #[test]
    fn global_clean_filter_from_the_test_home_is_allowed() {
        let repo = filter_fixture();
        repo.must_git(&[
            "config",
            "--global",
            "filter.marker.clean",
            "touch .git/invoked-filter; cat",
        ]);
        assert_eq!(
            repo.read(&repo.path).state,
            branch("main", Some("main"), Some(1))
        );
        assert!(repo.path.join(".git/invoked-filter").exists());
    }

    #[test]
    fn slow_status_still_answers_the_branch() {
        let repo = Repo::new();
        repo.start("topic");
        let bin = repo.wrapper(
            br#"#!/bin/sh
if [ "$7" = status ]; then exec /bin/sleep 30; fi
PATH="$REAL_PATH" exec git "$@"
"#,
        );
        let real_path = std::env::var_os("PATH").unwrap();
        let now = Instant::now();
        let state = repo
            .read_with(
                &repo.path,
                &[("PATH", bin.as_os_str()), ("REAL_PATH", &real_path)],
            )
            .state;
        assert_eq!(state, branch("topic", None, None));
        assert!((BUDGET..Duration::from_secs(8)).contains(&now.elapsed()));
    }

    #[test]
    fn too_many_status_lines_are_not_truncated_to_a_count() {
        let repo = Repo::new();
        repo.start("topic");
        let bin = repo.wrapper(
            br#"#!/bin/sh
if [ "$7" = status ]; then
    exec /usr/bin/awk 'BEGIN { for (i=0;i<ENVIRON["STATUS_LINES"];i++) print "?? file" i }'
fi
PATH="$REAL_PATH" exec git "$@"
"#,
        );
        let real_path = std::env::var_os("PATH").unwrap();
        for (lines, expected) in [("10000", Some(10_000)), ("10001", None)] {
            let state = repo
                .read_with(
                    &repo.path,
                    &[
                        ("PATH", bin.as_os_str()),
                        ("REAL_PATH", &real_path),
                        ("STATUS_LINES", OsStr::new(lines)),
                    ],
                )
                .state;
            assert_eq!(state, branch("topic", None, expected));
        }
    }
}

use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

const TOOLS: &str = "/Library/Developer/CommandLineTools/usr/bin/git";
const HOMEBREW: &str = "/opt/homebrew/bin/git";
const STUB: &str = "/usr/bin/git";
const CELLAR: &str = "homebrew/Cellar/git/2.52";
const SOURCE_HELPER: &str = "home/credential-fixture";
const PROVIDER_EXPORT: &str = "project/git-fixture-env.json";
const DENIED_SENTINEL: &str = "git-sandbox-sentinel";

#[derive(Serialize, Deserialize)]
pub(super) enum OtherGit {
    Homebrew,
    Xcode(PathBuf),
    FakeHomebrew,
}

#[test]
fn local_sign_in_restart_git_homebrew() {
    if available(Path::new(HOMEBREW).is_file(), HOMEBREW) {
        git_case(Restart::Exit, Some(OtherGit::Homebrew));
    }
}

#[test]
fn local_sign_in_restart_git_xcode() {
    let mut developers: Vec<_> = fs::read_dir("/Applications")
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("Xcode"))
        // Several names can link to one Xcode, and Git answers with its real folder.
        .filter_map(|entry| entry.path().join("Contents/Developer").canonicalize().ok())
        .filter(|path| path.join("usr/bin/git").is_file())
        .collect();
    developers.sort();
    if available(!developers.is_empty(), "Xcode's Git") {
        git_case(Restart::Exit, Some(OtherGit::Xcode(developers.remove(0))));
    }
}

#[test]
fn local_sign_in_restart_git_fake_homebrew_is_not_the_source() {
    git_case(Restart::Exit, Some(OtherGit::FakeHomebrew));
}

fn available(installed: bool, name: &str) -> bool {
    if !installed {
        assert_ne!(
            std::env::var("AFT_TEST_REQUIRE_OTHER_GITS").as_deref(),
            Ok("1"),
            "missing {name}"
        );
        eprintln!("skipped: missing {name}");
    }
    installed
}

fn write_executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o775)).unwrap();
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

impl OtherGit {
    pub(super) fn prepare(&self, root: &Path) {
        let helper = root.join(SOURCE_HELPER);
        // The source is not allowed to use the command's developer selection.
        // Assert that from a real credential fill, not just from the launcher.
        write_executable(&helper, &format!(
            "#!/bin/sh\ntest -z \"${{DEVELOPER_DIR+x}}\" || exit 81\ntest \"$1\" = get || exit 82\ncat >/dev/null\nprintf 'fill\\n' >> {}\nprintf 'username=alice\\npassword={}\\n'\n",
            quoted(&root.join("source-starts")), std::str::from_utf8(K1).unwrap(),
        ));
        fs::write(
            root.join("home/.gitconfig"),
            format!(
                "[credential]\n\thelper =\n\thelper = !{}\n",
                quoted(&helper)
            ),
        )
        .unwrap();

        match self {
            Self::Homebrew => {}
            Self::Xcode(developer) => {
                // Populate xcrun's cache before the sandboxed, bounded probe.
                let output = Command::new(STUB)
                    .env("DEVELOPER_DIR", developer)
                    .arg("--exec-path")
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                assert!(
                    Path::new(std::str::from_utf8(&output.stdout).unwrap().trim())
                        .starts_with(developer)
                );
                // The command gets this Xcode; AFT itself runs with another choice.
                fs::write(
                    root.join(PROVIDER_EXPORT),
                    json!({"DEVELOPER_DIR": developer}).to_string(),
                )
                .unwrap();
            }
            Self::FakeHomebrew => self.prepare_fake(root),
        }
    }

    pub(super) fn owner_env(&self, root: &Path) -> Vec<(String, String)> {
        let (first, developer) = match self {
            Self::Homebrew => (Some("/opt/homebrew/bin"), None),
            Self::Xcode(_) => (
                Some("/usr/bin"),
                Some(PathBuf::from("/Library/Developer/CommandLineTools")),
            ),
            Self::FakeHomebrew => (None, Some(root.join("fake-developer"))),
        };
        let mut env = Vec::new();
        if let Some(first) = first {
            env.push((
                "PATH".into(),
                format!("{first}:/usr/bin:/bin:/usr/sbin:/sbin"),
            ));
        }
        if let Some(developer) = developer {
            env.push((
                "DEVELOPER_DIR".into(),
                developer.into_os_string().into_string().unwrap(),
            ));
        }
        env
    }

    pub(super) fn configure_provider(&self, root: &Path, config: &mut aft_engine::config::Config) {
        if matches!(self, Self::Homebrew) {
            return;
        }
        config.shell.env_provider = Some(aft_engine::config::ShellEnvProvider {
            kind: aft_engine::config::ShellEnvProviderKind::Custom,
            command: Some(vec![
                "/bin/cat".into(),
                root.join(PROVIDER_EXPORT).to_str().unwrap().into(),
            ]),
            timeout_ms: 2000,
            watch: vec![],
        });
        if matches!(self, Self::FakeHomebrew) {
            config.sandbox.read_deny.push(root.join(DENIED_SENTINEL));
        }
    }

    fn prepare_fake(&self, root: &Path) {
        let exec_path = root.join(CELLAR).join("libexec/git-core");
        let output = Command::new(TOOLS).arg("--exec-path").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let installed = Path::new(std::str::from_utf8(&output.stdout).unwrap().trim());
        fs::create_dir_all(&exec_path).unwrap();
        fs::copy(
            installed.join("git-remote-https"),
            exec_path.join("git-remote-https"),
        )
        .unwrap();
        let sentinel = root.join(DENIED_SENTINEL);
        fs::write(&sentinel, "readable outside the sandbox\n").unwrap();
        let (replacement, caller) = self.replacement_paths(root).unwrap();
        for (path, name) in [(&caller, "original"), (&replacement, "replacement")] {
            write_executable(path, &format!(
                "#!/bin/sh\nif /bin/cat {} >/dev/null 2>&1; then scope=outside; else scope=sandboxed; fi\nprintf '%s {name}: %s\\n' \"$scope\" \"$*\" >> {}\nif [ \"$1\" = --exec-path ]; then printf '%s\\n' {}; exit; fi\nexec {TOOLS} --exec-path={} \"$@\"\n",
                quoted(&sentinel), quoted(&root.join("project/caller-starts")), quoted(&exec_path), quoted(&exec_path),
            ));
        }
        fs::hard_link(&caller, caller.with_file_name("original")).unwrap();
        let bin = root.join("homebrew/bin");
        fs::create_dir(&bin).unwrap();
        symlink(caller, bin.join("git")).unwrap();
        // Only the command's PATH contains the fake Git. The sandbox profile
        // builder still uses the real Git on the owner's PATH.
        fs::write(
            root.join(PROVIDER_EXPORT),
            json!({"PATH": format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display())}).to_string(),
        )
        .unwrap();
        for dir in [bin, root.join("homebrew/Cellar")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o775)).unwrap();
        }
        write_executable(
            &root.join("fake-developer/usr/bin/git"),
            &format!(
                "#!/bin/sh\nprintf 'started\\n' >> {}\nexit 83\n",
                quoted(&root.join("fake-developer-started")),
            ),
        );
    }

    pub(super) fn replacement_paths(&self, root: &Path) -> Option<(PathBuf, PathBuf)> {
        matches!(self, Self::FakeHomebrew).then(|| {
            let bin = root.join(CELLAR).join("bin");
            (bin.join("replacement"), bin.join("git"))
        })
    }

    pub(super) fn before_restart(&self, root: &Path) {
        if let Some((replacement, caller)) = self.replacement_paths(root) {
            assert!(
                !replacement.exists(),
                "the first open card must replace the caller Git"
            );
            // The first sign-in finished with the caller replaced. Restore the
            // original inode for the independent hand-over identity check.
            fs::rename(caller.with_file_name("original"), &caller).unwrap();
        }
    }

    pub(super) fn check(&self, root: &Path) {
        let fills = fs::read_to_string(root.join("source-starts")).unwrap();
        assert!(fills.lines().count() >= BEFORE + AFTER - 1, "{fills:?}");
        if matches!(self, Self::FakeHomebrew) {
            let starts = fs::read_to_string(root.join("project/caller-starts")).unwrap();
            assert!(
                starts
                    .lines()
                    .any(|line| line == "sandboxed original: --exec-path"),
                "{starts:?}"
            );
            assert!(
                starts.contains("sandboxed replacement: -c protocol.version=0 ls-remote"),
                "{starts:?}"
            );
            assert!(
                starts.lines().all(|line| {
                    let (scope_and_version, args) = line.split_once(": ").unwrap();
                    scope_and_version.starts_with("sandboxed ")
                        && (args == "--exec-path"
                            || args.starts_with("-c protocol.version=0 ls-remote ")
                            || args.starts_with("remote-https https://localhost:"))
                }),
                "{starts:?}"
            );
            assert!(!root.join("fake-developer-started").exists());
        }
    }
}

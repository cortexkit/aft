//! The shim that the person switched on, while no list of commands is in force:
//! Service Connections isn't there, or it stopped deciding. Reads run, and no
//! write does, also not with `GH_SHIM_BYPASS=operator`.

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

const NO_LIST: &str = "gh-shim: gh_shim_manifest_unavailable: This GitHub write is refused because Service Connections hasn't said which repositories have a GitHub bot. Nothing was sent. Start the command again. If it repeats, ask the person to check that Service Connections is installed and running, or to turn off `github.shim`. Otherwise the write could go out under the person's own GitHub login where a bot should write. Reads still work.\n";

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    state_home: PathBuf,
    state: PathBuf,
    config: PathBuf,
    bin: PathBuf,
    record: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let state_home = root.path().join("state");
        let state = state_home.join("cortexkit/aft/gh-shim");
        let config = root.path().join("config");
        let bin = root.path().join("bin");
        for dir in [&home, &state, &config, &bin] {
            fs::create_dir_all(dir).unwrap();
        }
        write_config(&config, json!({"github":{"shim":true}}));
        let record = root.path().join("upstream-record");
        let gh = bin.join("gh");
        fs::write(
            &gh,
            [
                "#!/bin/sh\n",
                crate::test_helpers::GH_SAME_NAME,
                "printf '%s\\n' \"$@\" > \"$FAKE_GH_RECORD\"\nprintf '%s\\n' \"$HOME\" \"$XDG_STATE_HOME\" \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \"${GH_SHIM_BYPASS-unset}\" >> \"$FAKE_GH_RECORD\"\nexit 73\n",
            ]
            .concat(),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _root: root,
            home,
            state_home,
            state,
            config,
            bin,
            record,
        }
    }

    fn command(&self, args: &[&str], bypass: bool) -> Command {
        let mut command = Command::new(aft_binary());
        command
            .env_clear()
            .arg("gh-shim")
            .args(args)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("AFT_GH_SHIM_STATE_DIR", &self.state)
            .env("AFT_STORAGE_DIR", self._root.path().join("storage"))
            .env("PATH", &self.bin)
            .env("GH_REPO", "cortexkit/aft")
            .env("GH_TOKEN", "synthetic-gh-token")
            .env("GITHUB_TOKEN", "synthetic-github-token")
            .env("FAKE_GH_RECORD", &self.record);
        if bypass {
            command.env("GH_SHIM_BYPASS", "operator");
        }
        command
    }

    fn run(&self, args: &[&str], bypass: bool) -> Output {
        let _ = fs::remove_file(&self.record);
        self.command(args, bypass).output().unwrap()
    }

    fn connect_daemon(&self, daemon: &SlowTestDaemon) {
        let connection = self._root.path().join("connection.json");
        daemon.write_connection_file(&connection);
        write_user_config(&self.config, &connection, Some(true));
    }

    fn disable_shim(&self) {
        let directory = self.config.join("cortexkit");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("aft.jsonc"), r#"{"github":{"shim":false}}"#).unwrap();
    }

    fn assert_passthrough(&self, args: &[&str], bypass: bool) {
        let output = self.run(args, bypass);
        assert_eq!(output.status.code(), Some(73), "{output:?}");
        let mut expected = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        expected.extend([
            self.home.display().to_string(),
            self.state_home.display().to_string(),
            "synthetic-gh-token".into(),
            "synthetic-github-token".into(),
            if bypass { "operator" } else { "unset" }.into(),
        ]);
        assert_eq!(
            fs::read_to_string(&self.record).unwrap(),
            format!("{}\n", expected.join("\n"))
        );
    }

    fn assert_refused(&self, args: &[&str], bypass: bool, text: &str) {
        let output = self.run(args, bypass);
        assert_eq!(output.status.code(), Some(86), "{args:?}: {output:?}");
        assert_eq!(output.stderr, text.as_bytes());
        assert!(
            !self.record.exists(),
            "refused command executed upstream gh"
        );
    }

    fn owners(&self) -> PathBuf {
        self.state.join("gh-live-owners.json")
    }

    fn assert_no_write_runs(&self) {
        for bypass in [false, true] {
            for args in [
                vec!["issue", "view", "1"],
                vec!["pr", "list"],
                vec!["api", "repos/cortexkit/aft/issues"],
                vec!["--version"],
                vec!["help"],
            ] {
                self.assert_passthrough(&args, bypass);
            }
            for repository in ["cortexkit/aft", "outside/unbound"] {
                for args in [
                    vec!["issue", "comment", "1", "--body", "offline"],
                    vec!["pr", "comment", "1", "--body", "offline"],
                    vec!["pr", "review", "1", "--comment", "--body", "offline"],
                    vec!["issue", "close", "1"],
                    vec!["pr", "close", "1"],
                    vec!["pr", "merge", "1", "--squash"],
                    vec!["api", "--method", "POST", "repos/cortexkit/aft/issues"],
                    vec!["unknown-extension", "write"],
                ] {
                    let args = [args, vec!["-R", repository]].concat();
                    self.assert_refused(&args, bypass, NO_LIST);
                }
            }
        }
    }
}

#[test]
fn gh_shim_without_a_list_no_write_runs_and_every_read_does() {
    Fixture::new().assert_no_write_runs();
}

/// The daemon's catalog says nothing about who decides, so the shim neither asks
/// for it nor waits for it.
#[test]
fn gh_shim_without_a_list_a_running_daemon_changes_nothing() {
    let fixture = Fixture::new();
    let daemon = SlowTestDaemon::spawn(SlowDaemonConfig {
        catalog_delay: Duration::from_secs(30),
        ..SlowDaemonConfig::default()
    });
    fixture.connect_daemon(&daemon);
    let write = ["issue", "comment", "1", "--body", "offline"];
    for bypass in [false, true] {
        fixture.assert_refused(&write, bypass, NO_LIST);
        fixture.assert_passthrough(&["issue", "view", "1"], bypass);
    }
    assert_eq!(daemon.catalog_requests(), 0);
}

/// Switched off, the shim stands aside, whatever Service Connections said.
#[test]
fn gh_shim_live_off_delegates_with_and_without_a_list() {
    let fixture = Fixture::new();
    let write = ["issue", "comment", "1", "--body", "offline"];
    fixture.assert_refused(&write, false, NO_LIST);
    fixture.disable_shim();
    for damaged in [None, Some(false), Some(true)] {
        match damaged {
            None => {}
            Some(false) => connect_bot(&fixture.state_home),
            Some(true) => fs::write(fixture.owners(), "{invalid").unwrap(),
        }
        for bypass in [false, true] {
            for args in [&write[..], &["pr", "merge", "1"], &["auth", "status"]] {
                fixture.assert_passthrough(args, bypass);
            }
        }
    }
}

#[test]
fn gh_shim_final_policy_check_runs_after_the_native_ticket_lookup() {
    let fixture = Fixture::new();
    connect_bot(&fixture.state_home);
    let owners = fixture.owners();
    let daemon = SlowTestDaemon::spawn_removing_during_session_lookup(owners.clone());
    fixture.connect_daemon(&daemon);
    let output = fixture
        .command(
            // The person's command in a repository with a bot. One without a bot
            // is looked up on GitHub first, which asks for the ticket earlier.
            &["pr", "merge", "1", "--squash", "-R", "cortexkit/aft"],
            true,
        )
        .env("AFT_GH_SHIM_TICKET", "synthetic-head-ticket")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    assert!(
        !owners.exists(),
        "the fake daemon did not receive the lookup: {output:?}"
    );
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    assert_eq!(output.stderr, b"gh-shim: gh_shim_manifest_unavailable: The list of GitHub bots changed before the command could run. Nothing was sent. Start the command again.\n");
    assert!(!fixture.record.exists());
}

#[test]
fn gh_shim_live_off_skips_captured_and_worker_shim_policies() {
    let fixture = Fixture::new();
    fixture.disable_shim();
    let write = ["issue", "comment", "1", "--body", "offline"];
    for policy in ["AFT_GH_SPEECH_PROVISIONED", "AFT_GH_WORKER_WRITE_POLICY"] {
        let output = fixture
            .command(&write, false)
            .env(policy, "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(73), "{policy}: {output:?}");
        assert!(output.stderr.is_empty(), "{policy}: {output:?}");
    }
}

#[test]
fn gh_shim_live_off_still_refuses_worker_writes() {
    let fixture = Fixture::new();
    fixture.disable_shim();
    let output = fixture
        .command(&["issue", "comment", "1", "--body", "offline"], false)
        .env("AFT_GH_SHIM_WORKER", "1")
        .env("AFT_GH_WORKER_WRITE_POLICY", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("gh_shim_worker_write_refused"),
        "{output:?}"
    );
    assert!(!fixture.record.exists(), "upstream gh ran: {output:?}");
}

#[test]
fn gh_shim_live_off_affects_new_children_but_not_an_already_launched_child() {
    use aft::config::Config;
    use std::io::Write;
    use std::process::{Child, Stdio};

    let fixture = Fixture::new();
    let storage = fixture._root.path().join("storage");
    let mut enabled = Config::default();
    enabled.github.shim = true;
    enabled.git.co_author = "auto".into();
    enabled.gh_shim.binary_path = Some(aft_binary());
    let spawn = |config: &Config| {
        let mut env = fixture
            .command(&[], false)
            .get_envs()
            .map(|(key, val)| {
                (
                    key.to_str().unwrap().to_owned(),
                    val.unwrap().to_str().unwrap().to_owned(),
                )
            })
            .collect();
        aft::agent_child_env::inject(config, &storage, &mut env, None).unwrap();
        Command::new("/bin/sh")
            .env_clear()
            .envs(env)
            .env("AFT_STORAGE_DIR", &storage)
            .env("AFT_GH_SHIM_STATE_DIR", &fixture.state)
            .arg("-c")
            .arg("read -r go || exit; printf '%s\\n' \"${AFT_GH_SHIM_ENABLED-unset}\"; exec gh issue comment 1 --body offline")
            .current_dir(&fixture.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let finish = |mut child: Child| {
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        child.wait_with_output().unwrap()
    };

    let old_child = spawn(&enabled);
    fixture.disable_shim();
    let mut candidate = enabled.clone();
    candidate.github.shim = false;
    let live = aft::config_live::apply_live_config(&enabled, &candidate, &enabled);
    let new = finish(spawn(&live.next));
    assert_eq!(new.status.code(), Some(73), "{new:?}");
    assert_eq!(new.stdout, b"unset\n");
    assert!(new.stderr.is_empty(), "{new:?}");
    fs::remove_file(&fixture.record).unwrap();

    let old = finish(old_child);
    assert_eq!(old.status.code(), Some(86), "{old:?}");
    assert_eq!(old.stdout, b"1\n");
    assert_eq!(old.stderr, NO_LIST.as_bytes());
    assert!(!fixture.record.exists());
}

#[test]
fn gh_shim_managed_entry_stays_enabled_without_a_valid_marker() {
    let fixture = Fixture::new();
    let shims = fixture._root.path().join("shims");
    fs::create_dir(&shims).unwrap();
    std::os::unix::fs::symlink(aft_binary(), shims.join("gh")).unwrap();
    let path = std::env::join_paths([&shims, &fixture.bin]).unwrap();
    let cmd = fixture.command(&[], true);
    for config in [
        "{broken",
        r#"{"github":{"shim":false},"harnesses":{"opencode":{"github":{"shim":true}}}}"#,
    ] {
        fs::write(fixture.config.join("cortexkit/aft.jsonc"), config).unwrap();
        for marker in [None, Some("invalid")] {
            let mut launch = Command::new("/bin/sh");
            launch
                .env_clear()
                .envs(
                    cmd.get_envs()
                        .filter_map(|(name, value)| Some((name, value?))),
                )
                .env("PATH", &path)
                .current_dir(&fixture.home)
                .args(["-c", "exec gh api -XPOST repos/o/r/actions/runs/42/approve"]);
            if let Some(marker) = marker {
                launch.env("AFT_GH_SHIM_ENABLED", marker);
            }
            let output = launch.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "{config}, {marker:?}: {output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("the approval is refused because Service Connections hasn't said"),
                "{output:?}"
            );
            assert!(!fixture.record.exists(), "{output:?}");
        }
    }
}

#[test]
fn gh_shim_bypass_delegates_with_an_alias_free_auth_snapshot() {
    use std::{io::Write, process::Stdio};

    let fixture = Fixture::new();
    let original = fixture.config.join("gh");
    fs::create_dir(&original).unwrap();
    fs::write(
        original.join("config.yml"),
        "git_protocol: ssh\naliases: {greeting: status}\n",
    )
    .unwrap();
    let hosts = "github.com:\n    user: fixture\n";
    fs::write(original.join("hosts.yml"), hosts).unwrap();
    fs::write(
        fixture.bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$GH_CONFIG_DIR"
printf 'git_protocol: https\naliases: {different: status}\n' > "$XDG_CONFIG_HOME/gh/config.yml"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$GH_CONFIG_DIR/config.yml"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$GH_CONFIG_DIR/hosts.yml"
read -r line || exit 75
printf '%s\n' "$line"
printf 'stand-in diagnostic\n' >&2
exit 73
"#,
    )
    .unwrap();
    let mut child = fixture
        .command(&["issue", "list"], true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stand-in input\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(73), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (path, contents) = stdout.split_once('\n').unwrap();
    assert!(!path.is_empty());
    assert_ne!(Path::new(path), original);
    assert_eq!(
        contents,
        format!("aliases: {{}}\ngit_protocol: \"ssh\"\n{hosts}stand-in input\n")
    );
    assert_eq!(output.stderr, b"stand-in diagnostic\n");
    assert!(!Path::new(path).exists(), "snapshot was not removed");
}

#[test]
fn gh_shim_bypass_forwards_termination_signals_and_removes_snapshot() {
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
        time::Instant,
    };

    let fixture = Fixture::new();
    fs::write(
        fixture.bin.join("gh"),
        r#"#!/bin/sh
trap 'trap - INT; kill -s INT "$$"' INT
trap 'trap - TERM; kill -s TERM "$$"' TERM
trap 'trap - HUP; kill -s HUP "$$"' HUP
printf '%s\n' "$GH_CONFIG_DIR"
read -r hold
"#,
    )
    .unwrap();
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let mut shim = fixture
            .command(&["issue", "list"], true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut path = String::new();
        BufReader::new(shim.stdout.take().unwrap())
            .read_line(&mut path)
            .unwrap();
        let path = Path::new(path.trim_end());
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Signal only the shim: the fake gh gets the signal only if the shim
        // forwards it. Its stdin must stay open until then.
        assert_eq!(unsafe { libc::kill(shim.id() as i32, signal) }, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = shim.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                drop(shim.stdin.take());
                let _ = shim.kill();
                let _ = shim.wait();
                panic!("gh shim did not exit after signal {signal}");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(128 + signal));
        assert!(
            !path.exists(),
            "snapshot was not removed after signal {signal}"
        );
    }
}

#[test]
fn gh_shim_without_a_list_safe_reads_keep_native_worker_guard() {
    let fixture = Fixture::new();
    let output = fixture
        .command(&["issue", "view", "1"], false)
        .env("AFT_GH_SHIM_WORKER", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("gh_shim_worker_native_gh"));
    assert!(!fixture.record.exists());
}

#[test]
fn gh_shim_without_a_list_a_saved_list_lets_no_write_run() {
    let fixture = Fixture::new();
    let view = write_speech_start_view(fixture._root.path());
    for bypass in [false, true] {
        for args in [
            vec!["issue", "comment", "1", "--body", "offline"],
            vec!["pr", "merge", "1", "--squash"],
        ] {
            let output = fixture
                .command(&args, bypass)
                .env("AFT_GH_SPEECH_PROVISIONED", "1")
                .env("AFT_GH_SPEECH_START_VIEW", &view)
                .env("AFT_GH_SHIM_TICKET", TEST_GH_SHIM_TICKET)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(86), "{output:?}");
            assert_eq!(output.stderr, NO_LIST.as_bytes());
            assert!(!fixture.record.exists());
            assert!(!fixture.state.join("operator-bypass.jsonl").exists());
        }
    }
}

#[test]
fn gh_shim_without_a_list_worker_refusal_keeps_priority_with_bypass() {
    let fixture = Fixture::new();
    let capability = fixture._root.path().join("capability");
    fs::write(&capability, "0123456789abcdef0123456789abcdef").unwrap();
    for policy_marker in [false, true] {
        for bypass in [false, true] {
            for args in [
                vec!["issue", "comment", "1", "--body", "offline"],
                vec!["pr", "merge", "1", "--squash"],
            ] {
                let mut command = fixture.command(&args, bypass);
                command
                    .env("AFT_GH_SHIM_WORKER", "1")
                    .env("AFT_GH_SPEECH_PROVISIONED", "1");
                if policy_marker {
                    command.env("AFT_GH_WORKER_WRITE_POLICY", "1");
                } else {
                    command
                        .env(
                            "AFT_GH_READ_SOCKET",
                            fixture._root.path().join("broker.sock"),
                        )
                        .env("AFT_GH_READ_CAPABILITY_FILE", &capability);
                }
                let output = command.output().unwrap();
                assert_eq!(output.status.code(), Some(86), "{output:?}");
                assert_eq!(
                    output.stderr,
                    b"gh-shim: gh_shim_worker_write_refused: workers cannot write to GitHub; report what should be posted to your parent instead\n"
                );
                assert!(!fixture.record.exists());
                assert!(!fixture.state.join("operator-bypass.jsonl").exists());
            }
        }
    }
}

#[test]
fn gh_shim_a_list_that_goes_while_the_route_is_checked_lets_no_write_run() {
    let fixture = Fixture::new();
    connect_bot(&fixture.state_home);
    let owners = fixture.owners();
    let daemon = SlowTestDaemon::spawn_with_owner_removal(
        SlowDaemonConfig {
            handshake_delay: Duration::ZERO,
            catalog_delay: Duration::ZERO,
            open_route_delay: Duration::ZERO,
            request_delay: Duration::ZERO,
            first_connection_only: false,
        },
        Some(owners.clone()),
    );
    let connection = fixture._root.path().join("connection.json");
    daemon.write_connection_file(&connection);
    write_user_config(&fixture.config, &connection, Some(true));
    let output = fixture
        .command(&["issue", "comment", "1", "--body", "offline"], false)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env("AFT_GH_SHIM_TICKET", TEST_GH_SHIM_TICKET)
        .output()
        .unwrap();
    assert!(!owners.exists(), "discovery must remove the owners");
    let rung: Value =
        serde_json::from_slice(&fs::read(fixture.state.join("rung-cache.json")).unwrap()).unwrap();
    assert_eq!(rung["rung"], "R3", "{rung}");
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    assert_eq!(output.stderr, NO_LIST.as_bytes());
    assert!(
        !fixture.record.exists(),
        "late refusal executed upstream gh"
    );
}

//! What the real program does with a write, an operator write and a read, for
//! each state a computer can be in.
//!
//! Each row names the files a computer has and the shell the command runs in.
//! The rule behind the table: a write never reaches the person's `gh` just
//! because something is missing, unreadable or unreachable. No daemon answers
//! in any row, so a write to a repository with a bot can't be sent as the bot.

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

const UPSTREAM_STATUS: i32 = 73;
const REFUSED: i32 = 86;

const BOT_REPOSITORY: &str = "example/project";
const OTHER_REPOSITORY: &str = "example/other";

/// Both files of one AFT that has the list of bots.
const OWNERS: &str = "gh-live-owners.json";
const KNOWN_BOTS: &str = "gh-known-bots.json";

/// The files that an AFT with a signed list of commands left behind. This AFT
/// reads none of them.
const FILES_OF_THE_SIGNED_LIST: [&str; 5] = [
    "gh-routing-manifest.json",
    "trust-root.json",
    "trust-root-generation.json",
    "last-valid-manifest.json",
    "manifest-version-high-water.json",
];

fn bots() -> String {
    json!({"format_version":1,"generation":1,"repositories":{BOT_REPOSITORY:"agent-one"}})
        .to_string()
}

/// How the shell got the shim.
#[derive(Clone, Copy, Debug)]
enum Entry {
    /// AFT marked the shell because `github.shim` is on.
    Marked,
    /// The `gh` that AFT installed, in a shell that lost the mark.
    Installed,
    /// AFT put the shim there because a bot is connected.
    Automatic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    /// The person's `gh` ran.
    Person,
    /// The person's `gh` ran, and the audit names the command.
    PersonAudited,
    /// Nothing ran. The refusal has this code.
    Refused(&'static str),
}

struct Computer {
    root: tempfile::TempDir,
}

impl Computer {
    fn new(files: &[(&str, String)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "state", "shims", "bin", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let gh = root.path().join("bin/gh");
        fs::write(
            &gh,
            // The first part answers which name a repository has today: the same.
            format!("#!/bin/sh\ncase \"$*\" in \"api repos/\"*\" --hostname github.com --jq .full_name\")\n  echo \"${{2#repos/}}\"\n  exit 0\nesac\nprintf ran > \"$FAKE_GH_RECORD\"\nexit {UPSTREAM_STATUS}\n"),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(aft_binary(), root.path().join("shims/gh")).unwrap();
        for (name, content) in files {
            fs::write(root.path().join("state").join(name), content).unwrap();
        }
        write_config(&root.path().join("config"), json!({"github":{"shim":true}}));
        Self { root }
    }

    fn run(&self, entry: Entry, args: &[&str], environment: &[(&str, &str)]) -> Output {
        let at = |name: &str| self.root.path().join(name);
        let _ = fs::remove_file(at("ran"));
        let mut command = match entry {
            Entry::Installed | Entry::Automatic => {
                let mut shell = Command::new("/bin/sh");
                shell.args(["-c", "exec gh \"$@\"", "sh"]);
                shell
            }
            Entry::Marked => {
                let mut shim = Command::new(aft_binary());
                shim.arg("gh-shim");
                shim
            }
        };
        command
            .env_clear()
            .args(args)
            .current_dir(at("home"))
            .env("HOME", at("home"))
            .env("XDG_CONFIG_HOME", at("config"))
            .env(
                "PATH",
                std::env::join_paths([
                    at("shims"),
                    at("bin"),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/bin"),
                ])
                .unwrap(),
            )
            .env("AFT_GH_SHIMS_DIR", at("shims"))
            .env("AFT_GH_SHIM_STATE_DIR", at("state"))
            .env("AFT_STORAGE_DIR", at("storage"))
            .env("FAKE_GH_RECORD", at("ran"));
        match entry {
            Entry::Marked => {
                command.env("AFT_GH_SHIM_ENABLED", "1");
            }
            Entry::Automatic => {
                command.env("AFT_GH_SHIM_AUTOMATIC", "1");
            }
            Entry::Installed => {}
        }
        command.envs(environment.iter().copied());
        command.output().unwrap()
    }

    fn check(
        &self,
        row: &str,
        entry: Entry,
        args: &[&str],
        environment: &[(&str, &str)],
        expected: Outcome,
    ) {
        let audit = self.root.path().join("state/operator-bypass.jsonl");
        let _ = fs::remove_file(&audit);
        let output = self.run(entry, args, environment);
        let about = format!("{row}, {entry:?}, {args:?}, {environment:?}: {output:?}");
        let ran = self.root.path().join("ran").exists();
        let stderr = String::from_utf8_lossy(&output.stderr);
        match expected {
            Outcome::Person | Outcome::PersonAudited => {
                assert_eq!(output.status.code(), Some(UPSTREAM_STATUS), "{about}");
                assert!(ran, "{about}");
                assert_eq!(
                    audit.exists(),
                    expected == Outcome::PersonAudited,
                    "{about}"
                );
            }
            Outcome::Refused(code) => {
                assert!(!ran, "the person's gh ran: {about}");
                assert_eq!(output.status.code(), Some(REFUSED), "{about}");
                assert!(stderr.contains(code), "{about}");
                assert!(!audit.exists(), "{about}");
            }
        }
    }
}

struct Row {
    name: &'static str,
    files: Vec<(&'static str, String)>,
    entries: &'static [Entry],
    /// A write to the repository that has a bot in the rows that know one.
    write: Outcome,
    /// The same with the operator's prefix.
    operator_write: Outcome,
    /// A write to a repository without a bot, and with the operator's prefix.
    other_write: Outcome,
    operator_other_write: Outcome,
}

const BY_SETTING: &[Entry] = &[Entry::Marked, Entry::Installed];
const NO_LIST: Outcome = Outcome::Refused("gh_shim_manifest_unavailable");
const NO_DAEMON: Outcome = Outcome::Refused("gh_shim_governance_unavailable");
const NO_BOT: Outcome = Outcome::Refused("gh_shim_unbound_target");

/// A row in which nobody decides, so every write is refused.
fn undecided(name: &'static str, files: Vec<(&'static str, String)>) -> Row {
    Row {
        name,
        files,
        entries: BY_SETTING,
        write: NO_LIST,
        operator_write: NO_LIST,
        other_write: NO_LIST,
        operator_other_write: NO_LIST,
    }
}

fn rows() -> Vec<Row> {
    let old_files = || {
        FILES_OF_THE_SIGNED_LIST
            .into_iter()
            .chain(["ever-governed"])
            .map(|name| (name, "{\"from\":\"an older AFT\"}".to_string()))
            .collect::<Vec<_>>()
    };
    let list_and_old_files = [vec![(OWNERS, bots())], old_files()].concat();
    let connected = |name, files| Row {
        name,
        files,
        entries: BY_SETTING,
        write: NO_DAEMON,
        operator_write: NO_DAEMON,
        other_write: NO_BOT,
        operator_other_write: Outcome::PersonAudited,
    };
    let unread = |name, content: &str| Row {
        name,
        files: vec![(OWNERS, content.to_string())],
        entries: BY_SETTING,
        // Any repository may have a bot, so the operator's prefix can't make
        // this comment the person's either.
        write: NO_BOT,
        operator_write: NO_BOT,
        other_write: NO_BOT,
        operator_other_write: NO_BOT,
    };
    vec![
        connected(
            "Service Connections decides, its list is saved, and nothing answers",
            vec![(OWNERS, bots())],
        ),
        connected(
            "the same on a computer that once accepted a signed list",
            list_and_old_files,
        ),
        unread(
            "Service Connections decides, but its list never came",
            r#"{"format_version":1}"#,
        ),
        unread("the saved list is damaged", "{not a list"),
        undecided("Service Connections was never installed", vec![]),
        undecided(
            "Service Connections stopped deciding; its last list is kept",
            vec![(KNOWN_BOTS, bots())],
        ),
        undecided(
            "the saved list has a format of a newer AFT",
            vec![(OWNERS, r#"{"format_version":2}"#.to_string())],
        ),
        undecided(
            "a computer that once accepted a signed list, and nobody decides",
            old_files(),
        ),
        Row {
            name: "without a setting, a bot is known and nothing answers",
            files: vec![(OWNERS, bots())],
            entries: &[Entry::Automatic],
            write: NO_DAEMON,
            operator_write: NO_DAEMON,
            // The shim stands aside there, so it writes no audit either.
            other_write: Outcome::Person,
            operator_other_write: Outcome::Person,
        },
        Row {
            name: "without a setting, Service Connections stopped deciding",
            files: vec![(KNOWN_BOTS, bots())],
            entries: &[Entry::Automatic],
            write: NO_BOT,
            operator_write: NO_BOT,
            other_write: Outcome::Person,
            operator_other_write: Outcome::Person,
        },
        Row {
            name: "without a setting, the record of bots is gone",
            files: vec![],
            entries: &[Entry::Automatic],
            write: NO_BOT,
            operator_write: NO_BOT,
            other_write: NO_BOT,
            operator_other_write: NO_BOT,
        },
    ]
}

const OPERATOR: (&str, &str) = ("GH_SHIM_BYPASS", "operator");

fn comment_on(repository: &str) -> [&str; 7] {
    ["issue", "comment", "7", "-R", repository, "--body", "x"]
}

#[test]
fn gh_shim_each_state_keeps_a_write_away_from_the_persons_login() {
    for row in rows() {
        let computer = Computer::new(&row.files);
        for entry in row.entries {
            for (repository, environment, expected) in [
                (BOT_REPOSITORY, &[][..], row.write),
                (BOT_REPOSITORY, &[OPERATOR][..], row.operator_write),
                (OTHER_REPOSITORY, &[][..], row.other_write),
                (OTHER_REPOSITORY, &[OPERATOR][..], row.operator_other_write),
            ] {
                let args = comment_on(repository);
                computer.check(row.name, *entry, &args, environment, expected);
            }
            for environment in [&[][..], &[OPERATOR]] {
                let read = ["issue", "view", "7", "-R", BOT_REPOSITORY];
                computer.check(row.name, *entry, &read, environment, Outcome::Person);
            }
        }
    }
}

/// A worker's shell never uses the person's `gh`, whatever decides. It reads
/// through the broker of the daemon, which this shell can't reach.
#[test]
fn gh_shim_each_state_keeps_a_workers_shell_away_from_the_persons_login() {
    let worker = ("AFT_GH_SHIM_WORKER", "1");
    let no_writes = ("AFT_GH_WORKER_WRITE_POLICY", "1");
    for row in rows() {
        let computer = Computer::new(&row.files);
        for entry in row.entries {
            for environment in [&[worker, no_writes][..], &[worker, no_writes, OPERATOR]] {
                for repository in [BOT_REPOSITORY, OTHER_REPOSITORY] {
                    computer.check(
                        row.name,
                        *entry,
                        &comment_on(repository),
                        environment,
                        Outcome::Refused("gh_shim_worker_write_refused"),
                    );
                }
                let read = computer.run(
                    *entry,
                    &["issue", "view", "7", "-R", BOT_REPOSITORY],
                    environment,
                );
                assert_eq!(read.status.code(), Some(REFUSED), "{}: {read:?}", row.name);
                assert!(!computer.root.path().join("ran").exists(), "{}", row.name);
            }
        }
    }
}

/// Whatever `github.shim` says or does not say, a person without a bot uses
/// `gh` as themselves. Only turning the shim on by hand changes that.
///
/// The shells come from the same function that prepares every agent's shell.
#[test]
fn gh_shim_a_person_who_set_nothing_and_has_no_bot_uses_gh_as_themselves() {
    let _env = crate::test_helpers::process_env_lock();
    let no_bots = json!({"format_version":1,"generation":1,"repositories":{}}).to_string();
    let after_a_signed_list = FILES_OF_THE_SIGNED_LIST
        .into_iter()
        .chain(["ever-governed"])
        .map(|name| (name, "{\"from\":\"an older AFT\"}".to_string()))
        .collect::<Vec<_>>();
    for (row, files) in [
        // Only the daemon writes the shim's state files, and only once Service
        // Connections has answered it. So the state folder is empty for a person
        // who uses the plugins alone, or the daemon without Service Connections.
        ("no service, or no Service Connections", vec![]),
        (
            "Service Connections is there, and no bot is connected",
            vec![(OWNERS, no_bots)],
        ),
        (
            "an older AFT once accepted a signed list here",
            after_a_signed_list,
        ),
    ] {
        let computer = Computer::new(&files);
        let at = |name: &str| computer.root.path().join(name);
        write_config(&at("config"), json!({}));
        // The files below are read in this process, as the daemon reads them.
        let _state = StateFolder::set(&at("state"));
        let mut config = aft::config::Config::default();
        config.gh_shim.binary_path = Some(aft_binary());
        // What the configuration of a person who set nothing resolves to.
        (config.github.shim, config.github.shim_automatic) = (false, true);
        let mut environment = [
            ("HOME", at("home")),
            ("XDG_CONFIG_HOME", at("config")),
            ("FAKE_GH_RECORD", at("ran")),
        ]
        .map(|(name, path)| (name.to_string(), path.to_str().unwrap().to_string()))
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
        environment.insert(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", at("bin").display()),
        );
        aft::agent_child_env::inject(&config, &at("storage"), &mut environment, None).unwrap();
        for args in [
            &comment_on(OTHER_REPOSITORY)[..],
            &["pr", "create", "-R", OTHER_REPOSITORY, "-t", "t", "-b", "b"],
            &["auth", "token"],
            &["issue", "list", "-R", OTHER_REPOSITORY],
        ] {
            let _ = fs::remove_file(at("ran"));
            let output = Command::new("/bin/sh")
                .env_clear()
                .envs(&environment)
                .current_dir(at("home"))
                .args(["-c", "exec gh \"$@\"", "sh"])
                .args(args)
                .output()
                .unwrap();
            let about = format!("{row}, {args:?}: {output:?}");
            assert_eq!(output.status.code(), Some(UPSTREAM_STATUS), "{about}");
            assert!(at("ran").exists(), "{about}");
            assert!(output.stderr.is_empty(), "{about}");
        }
    }
}

/// The state folder of this process while it lives.
struct StateFolder(Option<std::ffi::OsString>);

impl StateFolder {
    fn set(folder: &Path) -> Self {
        let before = std::env::var_os("AFT_GH_SHIM_STATE_DIR");
        std::env::set_var("AFT_GH_SHIM_STATE_DIR", folder);
        Self(before)
    }
}

impl Drop for StateFolder {
    fn drop(&mut self) {
        match &self.0 {
            Some(before) => std::env::set_var("AFT_GH_SHIM_STATE_DIR", before),
            None => std::env::remove_var("AFT_GH_SHIM_STATE_DIR"),
        }
    }
}

/// The mark of a bot's shell sends every write to the bot, also in a shell that
/// started before AFT was updated and saved a signed list then.
#[test]
fn gh_shim_a_shell_that_saved_a_signed_list_writes_nothing_as_the_person() {
    use sha2::Digest;

    let envelope = br#"{"artifact_id":"gh-routing-manifest","envelope_version":2}"#.to_vec();
    let ticket: Vec<u8> = (0..TEST_GH_SHIM_TICKET.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&TEST_GH_SHIM_TICKET[index..index + 2], 16).unwrap())
        .collect();
    for files in [vec![], vec![(OWNERS, bots())]] {
        let computer = Computer::new(&files);
        let view = computer.root.path().join("speech-start.json");
        fs::write(
            &view,
            json!({
                "ticket_digest": blake3::derive_key("aft-gh-speech-ticket-v1", &ticket).to_vec(),
                "policy": {
                    "artifact_id": "gh-routing-manifest",
                    "version": 20,
                    "digest": sha2::Sha256::digest(&envelope).to_vec(),
                    "signed_envelope": envelope,
                },
            })
            .to_string(),
        )
        .unwrap();
        let expected = if files.is_empty() {
            NO_LIST
        } else {
            Outcome::Refused("gh_shim_seam_refusal")
        };
        computer.check(
            "a shell from before the update",
            Entry::Marked,
            &comment_on(BOT_REPOSITORY),
            &[
                ("AFT_GH_SPEECH_PROVISIONED", "1"),
                ("AFT_GH_SPEECH_START_VIEW", view.to_str().unwrap()),
                ("AFT_GH_SHIM_TICKET", TEST_GH_SHIM_TICKET),
            ],
            expected,
        );
    }
}

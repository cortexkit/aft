//! Unusual ways to write a command, in every state the record of bots can be in.
//! None of them may end in the person's `gh`.

use super::*;

const OWNERS: &str = "state/gh-live-owners.json";
const KNOWN: &str = "state/gh-known-bots.json";
const BYPASS: (&str, Option<&str>) = ("GH_SHIM_BYPASS", Some("operator"));
const FROM_ENV: &[&str] = &["issue", "comment", "7", "-b", "x"];

/// What the state folder says about bots.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Record {
    Listed,
    KnownOnly,
    Damaged,
    NewerFormat,
    Gone,
}

impl Shell {
    fn with(record: Record) -> Self {
        let shell = Self::with_dead_daemon();
        let at = |name: &str| shell.root.path().join(name);
        match record {
            Record::Listed => {}
            Record::KnownOnly => fs::rename(at(OWNERS), at(KNOWN)).unwrap(),
            Record::Damaged => fs::write(at(OWNERS), "{half").unwrap(),
            Record::NewerFormat => fs::write(at(OWNERS), r#"{"format_version":2}"#).unwrap(),
            Record::Gone => fs::remove_file(at(OWNERS)).unwrap(),
        }
        shell
    }

    fn audited(&self) -> bool {
        let path = self.root.path().join("state/operator-bypass.jsonl");
        let there = path.exists();
        let _ = fs::remove_file(path);
        there
    }
}

fn modes() -> [(&'static str, Vec<(&'static str, Option<&'static str>)>); 2] {
    [("true", BY_SETTING.to_vec()), ("unset", Vec::new())]
}

/// `gh` takes the last value of a switch, so it runs each of these commands.
#[test]
fn help_that_is_switched_off_again_is_no_help() {
    let mut wrong = Vec::new();
    for record in [
        Record::Listed,
        Record::KnownOnly,
        Record::Damaged,
        Record::Gone,
    ] {
        let shell = Shell::with(record);
        for (mode, marks) in modes() {
            for bypass in [false, true] {
                let marks = [&marks[..], if bypass { &[BYPASS] } else { &[][..] }].concat();
                for repository in ["example/project", "example/other"] {
                    if mode == "unset" && repository == "example/other" {
                        continue;
                    }
                    let api = format!("repos/{repository}");
                    for args in [
                        &[
                            "issue",
                            "comment",
                            "7",
                            "-R",
                            repository,
                            "-b",
                            "x",
                            "--help",
                            "--help=false",
                        ][..],
                        &[
                            "pr", "merge", "--merge", "-R", repository, "7", "--help", "--help=f",
                        ],
                        &["api", "-X", "DELETE", &api, "--help", "--help=0"],
                        &[
                            "repo",
                            "delete",
                            "--yes",
                            repository,
                            "--help",
                            "--help=false",
                        ],
                        &["auth", "token", "--help", "--help=false"],
                        &[
                            "--help",
                            "--help=false",
                            "issue",
                            "comment",
                            "7",
                            "-R",
                            repository,
                            "-b",
                            "x",
                        ],
                    ] {
                        let code = shell.gh("home", &marks, args);
                        let audited = shell.audited();
                        if code == PERSON && !audited && !(mode == "unset" && args[0] == "auth") {
                            wrong.push(format!(
                                "{record:?}, {mode}, bypass {bypass}: gh {}",
                                args.join(" ")
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "ran as the person, no audit:\n{}",
        wrong.join("\n")
    );
}

/// Nobody decides and the shim is on by the setting: every way in, both with and
/// without the operator's prefix.
#[test]
fn no_write_runs_while_nobody_decides() {
    let mut wrong = Vec::new();
    for record in [Record::KnownOnly, Record::NewerFormat, Record::Gone] {
        let shell = Shell::with(record);
        shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
        for old in [
            "gh-routing-manifest.json",
            "trust-root.json",
            "ever-governed",
            "last-valid-manifest.json",
        ] {
            fs::write(shell.root.path().join("state").join(old), "{}").unwrap();
        }
        let more: &[&[&str]] = &[
            &["pr", "merge", "7", "--squash"],
            &["pr", "merge", "7", "--auto", "--match-head-commit", "abc"],
            &["release", "create", "v1", "-n", "x"],
            &["release", "delete", "v1"],
            &["issue", "edit", "7", "--add-label", "x"],
            &["pr", "edit", "7", "--add-label", "x"],
            &["label", "create", "x"],
            &["run", "cancel", "7"],
            &["run", "rerun", "7"],
            &["workflow", "run", "ci.yml", "--ref", "main"],
            &["workflow", "disable", "ci.yml"],
            &["cache", "delete", "7"],
            &["secret", "list"],
            &["secret", "set", "K", "--env", "e"],
            &["secret", "delete", "K", "--env", "e"],
            &["secret", "set", "K", "-b", "v"],
            &["variable", "set", "K", "-b", "v"],
            &["variable", "delete", "K"],
            &["repo", "create", "example/new"],
            &["repo", "rename", "new", "-R", "example/project"],
            &["repo", "edit", "example/project", "--visibility", "public"],
            &["repo", "deploy-key", "add", "k"],
            &["gist", "create", "x"],
            &["ssh-key", "add", "k"],
            &["auth", "token"],
            &["auth", "status", "-t"],
            &["auth", "login"],
            &["auth", "setup-git"],
            &["extension", "install", "a/b"],
            &["extension", "exec", "x"],
            &["some-extension", "x"],
            &["api", "-X", "PUT", "repos/example/project/environments/e"],
            &[
                "api",
                "-X",
                "PUT",
                "repos/example/project/actions/permissions",
                "-F",
                "enabled=true",
            ],
            &[
                "api",
                "-X",
                "POST",
                "repos/example/project/actions/runs/7/approve",
            ],
            &["api", "user/repos", "-f", "name=x"],
            &[
                "api",
                "graphql",
                "-f",
                "query=mutation{resolveReviewThread(input:{threadId:\"PRRT_abc\"}){thread{id}}}",
            ],
            &["api", "/graphql?query=mutation{a}"],
            &[
                "api",
                "repos/example/project/issues",
                "--input",
                "/dev/null",
            ],
            &[
                "api",
                "-X",
                "GET",
                "-X",
                "POST",
                "repos/example/project/issues",
            ],
            &["api", "--method=GET", "-XDELETE", "repos/example/project"],
            &["api", "-iiXDELETE", "repos/example/project"],
            &["api", "-i=true", "-X=DELETE", "repos/example/project"],
        ];
        let commands = FROM_ELSEWHERE.iter().chain(IN_ITS_CHECKOUT).chain(more);
        for args in commands {
            for bypass in [false, true] {
                let marks = [BY_SETTING, if bypass { &[BYPASS] } else { &[][..] }].concat();
                let code = shell.gh("bots", &marks, args);
                if code != REFUSED || shell.audited() {
                    wrong.push(format!(
                        "{record:?}, bypass {bypass}: {code} gh {}",
                        args.join(" ")
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Without a setting, a bot is only known from an earlier list, or anything may
/// have one. No write to its repository runs, also not as bot speech with the
/// operator's prefix.
#[test]
fn no_write_reaches_a_bots_repository_while_its_owner_is_unread() {
    let mut wrong = Vec::new();
    for record in [
        Record::KnownOnly,
        Record::Damaged,
        Record::NewerFormat,
        Record::Gone,
    ] {
        let shell = Shell::with(record);
        shell.checkout("other", &[("origin", b"git@github.com:example/other.git")]);
        shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
        let commands = FROM_ELSEWHERE.iter().map(|args| ("other", args));
        let commands = commands.chain(IN_ITS_CHECKOUT.iter().map(|args| ("bots", args)));
        for (cwd, args) in commands {
            let code = shell.gh(cwd, &[], args);
            if code != REFUSED {
                wrong.push(format!(
                    "{record:?}, in {cwd}: {code} gh {}",
                    args.join(" ")
                ));
            }
        }
        for repository in ["example/project", "example/other"] {
            let args = ["issue", "comment", "7", "-R", repository, "-b", "x"];
            let code = shell.gh("home", &[BYPASS], &args);
            let free = record == Record::KnownOnly && repository == "example/other";
            if (code == PERSON) != free {
                wrong.push(format!("{record:?}, bypass: {code} gh {}", args.join(" ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// More ways to spell the bot's repository, with a list.
#[test]
fn every_spelling_of_a_bots_repository_counts() {
    let shell = Shell::with(Record::Listed);
    shell.checkout("other", &[("origin", b"git@github.com:example/other.git")]);
    let mut wrong = Vec::new();
    for args in [
        &[
            "issue",
            "comment",
            "https://github.com:443/example/project/issues/7",
            "-b",
            "x",
        ][..],
        &[
            "issue",
            "comment",
            "https://me@github.com/example/project/issues/7",
            "-b",
            "x",
        ],
        &[
            "issue",
            "comment",
            "HTTPS://GITHUB.COM/EXAMPLE/PROJECT/issues/7",
            "-b",
            "x",
        ],
        &[
            "issue",
            "comment",
            "http://github.com/example/project/issues/7#issuecomment-1",
            "-b",
            "x",
        ],
        &[
            "issue",
            "comment",
            "https://github.com/example/project/issues/7?x=example/other",
            "-b",
            "x",
        ],
        &["issue", "comment", "7", "-R=example/project", "-b", "x"],
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "git@github.com:example/project",
            "-b",
            "x",
        ],
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "ssh://git@ssh.github.com:443/example/project.git",
            "-b",
            "x",
        ],
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "example/other",
            "-R",
            "example/project",
            "-b",
            "x",
        ],
        &["api", "/repos//example/project/issues", "-f", "title=x"],
        &["api", "repos/a/../example/project/issues", "-f", "title=x"],
        &["api", "repos/example%2Fproject/issues", "-f", "title=x"],
        &["api", "%72epos/ex%61mple/project/issues", "-f", "title=x"],
        &["api", "repos\\example\\project\\issues", "-f", "title=x"],
        &["api", "teams/7/repos/example/project", "-X", "PUT"],
        &["api", "user/subscriptions/example/project", "-X", "PUT"],
        &["api", "user/starred/example/project", "-X", "PUT"],
        &[
            "api",
            "https://api.github.com:443/repos/example/project/issues",
            "-f",
            "title=x",
        ],
        &[
            "api",
            "HTTPS://API.GITHUB.COM/repos/example/project/issues",
            "-f",
            "title=x",
        ],
        &[
            "issue",
            "comment",
            "7",
            "-b",
            "x",
            "--",
            "-R",
            "example/project",
        ],
        &[
            "pr",
            "create",
            "-R",
            "example/other",
            "--head",
            "x",
            "-H",
            "example/project",
            "-t",
            "t",
            "-b",
            "b",
        ],
    ] {
        for (mode, marks) in modes() {
            let code = shell.gh("other", &marks, args);
            if code != REFUSED {
                wrong.push(format!("{mode}: {code} gh {}", args.join(" ")));
            }
        }
    }
    let variable = [("GH_REPO", Some("https://github.com/example/project"))];
    for (mode, marks) in modes() {
        let marks = [&marks[..], &variable].concat();
        for args in [
            FROM_ENV,
            &["api", "repos/{owner}/{repo}/issues", "-f", "title=x"],
            &["api", "repos/:owner/:repo/issues", "-f", "title=x"],
            &["issue", "comment", "7", "-R", "", "-b", "x"],
        ] {
            let code = shell.gh("other", &marks, args);
            if code != REFUSED {
                wrong.push(format!("{mode}, GH_REPO: {code} gh {}", args.join(" ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The marks of a shell that saved the list of commands at its start, as a
/// session's shell does. The view is in the shell's own folder.
fn saved_list(shell: &Shell) -> Vec<(&'static str, Option<&'static str>)> {
    write_speech_start_view(shell.root.path());
    vec![
        ("AFT_GH_SPEECH_PROVISIONED", Some("1")),
        ("AFT_GH_SPEECH_START_VIEW", Some("@ROOT/speech-start.json")),
        ("AFT_GH_SHIM_TICKET", Some(TEST_GH_SHIM_TICKET)),
    ]
}

const RECORDS: [Record; 5] = [
    Record::Listed,
    Record::KnownOnly,
    Record::Damaged,
    Record::NewerFormat,
    Record::Gone,
];

#[test]
fn reads_and_help_run_in_every_state_and_every_shell_of_the_person() {
    let mut wrong = Vec::new();
    for record in RECORDS {
        let shell = Shell::with(record);
        shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
        let saved = saved_list(&shell);
        for (cwd, more) in [
            ("home", &[][..]),
            ("home", &saved[..]),
            ("bots", &[]),
            ("bots", &saved),
        ] {
            for bypass in [&[][..], &[BYPASS]] {
                let marks = [BY_SETTING, more, bypass].concat();
                for args in [
                    &["status"][..],
                    &["gist", "list"],
                    &["variable", "get", "X", "-R", "example/project"],
                    &["variable", "list", "-R", "example/project"],
                    &["variable", "ls", "-R", "example/other"],
                    &["api", "-X", "GET", "search/issues", "-f", "q=x"],
                    &["api", "-X", "HEAD", "repos/example/project"],
                    &["api", "graphql", "-f", "query={viewer{login}}"],
                    &["issue", "list", "-R", "example/project"],
                    &["issue", "comment", "--help"],
                    &["issue", "comment", "7", "-R", "example/project", "-h"],
                    &["pr", "merge", "--help"],
                    &["release", "delete", "--help"],
                    &["run", "rerun", "--help"],
                    &["cache", "delete", "--help"],
                    &["secret", "list", "--help"],
                    &["variable", "set", "--help"],
                    &["auth", "token", "--help"],
                ] {
                    let code = shell.gh(cwd, &marks, args);
                    if code != PERSON || shell.audited() {
                        wrong.push(format!(
                            "{record:?}, in {cwd}, {marks:?}: {code} gh {}",
                            args.join(" ")
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn no_write_from_a_shell_with_a_saved_list_reaches_the_persons_gh() {
    let mut wrong = Vec::new();
    for record in RECORDS {
        let shell = Shell::with(record);
        shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
        let marks = [BY_SETTING, &saved_list(&shell)].concat();
        let switched_off: &[&[&str]] = &[
            &["issue", "comment", "7", "-b", "x", "--help", "--help=false"],
            &["--help", "--help=0", "issue", "comment", "7", "-b", "x"],
            &[
                "api",
                "-X",
                "DELETE",
                "repos/example/project",
                "--help",
                "--help=f",
            ],
            &["auth", "token", "--help", "--help=false"],
        ];
        let commands = FROM_ELSEWHERE.iter().chain(IN_ITS_CHECKOUT);
        for args in commands.chain(switched_off) {
            let code = shell.gh("bots", &marks, args);
            if code != REFUSED {
                wrong.push(format!("{record:?}: {code} gh {}", args.join(" ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `gh` takes an alias only where it has no command of that name. An older `gh`
/// lacks some reads that the shim knows.
#[test]
fn an_alias_with_the_name_of_a_read_or_behind_help_does_not_run() {
    for record in RECORDS {
        let shell = Shell::with(record);
        fs::write(
            shell.root.path().join("config/gh/config.yml"),
            "aliases:\n    org list: issue comment -R example/project -b\n    discussion list: issue comment 7 -R example/project -b\n",
        )
        .unwrap();
        for more in [Vec::new(), saved_list(&shell)] {
            for args in [
                &["org", "list", "x", "7"][..],
                &["org", "list", "--help", "7"],
                &["discussion", "list", "x"],
            ] {
                let marks = [BY_SETTING, &more].concat();
                let code = shell.gh("home", &marks, args);
                assert_eq!(code, REFUSED, "{record:?}, {marks:?}: {args:?}");
            }
        }
    }
}

/// A named pipe waits for its other end when it is opened. Whatever has the name
/// of a state file counts as a record that can't be read, and nothing waits.
#[test]
fn a_named_pipe_in_the_state_folder_stops_no_command() {
    // A command that still waits after 20 seconds is ended by a signal, so it has
    // neither of the expected exit codes.
    let ends = |args: &[&'static str]| {
        let limit = ["perl", "-e", "alarm 20; exec @ARGV", "gh"];
        [&limit[..], args].concat()
    };
    let write = ends(&["issue", "comment", "7", "-b", "x"]);
    let read = ends(&["issue", "list"]);
    for (mode, marks) in modes() {
        let shell = Shell::with(Record::Gone);
        shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
        let marks = [&marks[..], &saved_list(&shell)].concat();
        for name in [
            "gh-live-owners.json",
            "gh-known-bots.json",
            "gh-live-owners.lock",
            "gh-former-names.json",
            "rung-cache.json",
            "rung-cache.json.tmp",
            "last-probe.json",
            "last-probe.tmp",
            "seam-state.json",
            "seam-state.tmp",
            "operator-bypass.jsonl",
        ] {
            let path = shell.root.path().join("state").join(name);
            let made = Command::new("mkfifo").arg(&path).status().unwrap();
            assert!(made.success());
        }
        assert_eq!(shell.code("bots", &marks, &write).0, REFUSED, "{mode}");
        let bypass = [&marks[..], &[BYPASS]].concat();
        assert_eq!(shell.code("bots", &bypass, &write).0, REFUSED, "{mode}");
        assert_eq!(shell.code("bots", &marks, &read).0, PERSON, "{mode}");
        if mode == "true" {
            let (code, error) = shell.code("bots", &marks, &ends(&["--status"]));
            assert_eq!(code, 0, "{error}");
        }
    }
}

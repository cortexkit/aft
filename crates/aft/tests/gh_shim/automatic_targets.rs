//! Real commands in both modes: a write that names or lies in a repository with
//! a bot, and that `github.shim: true` refuses, never ends in the person's `gh`.
//!
//! Add a command here when `gh` gets a new way to name a repository. All flags
//! and address forms are covered by `gh_shim/automatic_target_tests.rs`.

use super::*;

const PERSON: i32 = 73;
const REFUSED: i32 = 86;
/// The marks of a shell whose AFT has `github.shim: true`.
const BY_SETTING: &[(&str, Option<&str>)] = &[
    ("AFT_GH_SHIM_AUTOMATIC", None),
    ("AFT_GH_SHIM_ENABLED", Some("1")),
];
const HEADER: &str = "Accept: application/vnd.github+json";
const COMMENTS: &str = "repos/example/project/issues/7/comments";
const ISSUE: &str = "https://github.com/example/project/issues/7";
const PULL: &str = "https://github.com/example/project/pull/7";
const OTHER_ISSUE: &str = "https://github.com/example/other/issues/9";
const MUTATION: &str =
    "query=mutation{addComment(input:{subjectId:\"I_1\",body:\"x\"}){clientMutationId}}";

/// Writes to the bot's repository from the checkout of another one.
const FROM_ELSEWHERE: &[&[&str]] = &[
    &["issue", "comment", "7", "-R", "example/project", "-b", "x"],
    &["issue", "comment", "7", "--repo=Example/Project", "-b", "x"],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "https://github.com/example/project.git",
        "-b",
        "x",
    ],
    &["issue", "comment", ISSUE, "-b", "x"],
    &["api", COMMENTS, "-f", "body=x"],
    &["repo", "delete", "example/project", "--yes"],
    &["repo", "sync", "example/project"],
    &["issue", "comment", "7", "-Rexample/project", "-b", "x"],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "GitHub.com/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "https://www.github.com/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "ssh://git@github.com:22/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "https://www.github.com/example/project/issues/7",
        "-b",
        "x",
    ],
    &["issue", "comment", ISSUE, "-R", "example/other", "-b", "x"],
    &[
        "discussion",
        "comment",
        "https://github.com/example/project/discussions/7",
        "-b",
        "x",
    ],
    &["pr", "review", "-a", PULL, "-b", "LGTM"],
    &["pr", "review", "-r", PULL, "-b", "no"],
    &["pr", "review", "--approve", PULL],
    &["pr", "merge", "-m", PULL],
    &["pr", "merge", "-r", PULL],
    &[
        "api",
        "--method",
        "POST",
        "-H",
        HEADER,
        "/repos/example/project/issues/7/comments",
        "-f",
        "body=x",
    ],
    &[
        "api",
        "--header",
        HEADER,
        "-X",
        "DELETE",
        "/repos/example/project/git/refs/heads/x",
    ],
    &["api", "--hostname", "github.com", COMMENTS, "-f", "body=x"],
    &["api", "-q", ".id", COMMENTS, "-f", "body=x"],
    &[
        "api",
        "https://api.github.com/repos/example/project/issues/7/comments",
        "-f",
        "body=x",
    ],
    &[
        "api",
        "-X",
        "PATCH",
        "repos/example/project?x=1",
        "-f",
        "description=x",
    ],
    &[
        "api",
        "repositories/12345/issues/7/comments",
        "-f",
        "body=x",
    ],
    &["api", "graphql", "-f", MUTATION],
    &["issue", "transfer", "7", "example/project"],
    &["issue", "develop", "7", "--branch-repo", "example/project"],
    &["repo", "delete", "project", "--yes"],
    &["repo", "archive", "project", "--yes"],
    &["bot-comment-alias", "7"],
    &["issue", "comment", "7", "-R", "not-a-repository", "-b", "x"],
];

/// Writes in the bot's own checkout.
const IN_ITS_CHECKOUT: &[&[&str]] = &[
    &["issue", "comment", "7", "-b", "x"],
    &["issue", "comment", "7", "-b", OTHER_ISSUE],
    &["issue", "close", "7", "-c", OTHER_ISSUE],
    &["issue", "close", "7", "--duplicate-of", OTHER_ISSUE],
    &[
        "issue",
        "create",
        "-t",
        "t",
        "-b",
        "b",
        "--parent",
        OTHER_ISSUE,
    ],
    &[
        "issue",
        "create",
        "-t",
        "t",
        "-b",
        "b",
        "--blocked-by",
        OTHER_ISSUE,
    ],
    &["issue", "edit", "7", "--add-blocked-by", OTHER_ISSUE],
    &["pr", "review", "7", "-a", "-b", OTHER_ISSUE],
    &["pr", "review", "7", "-r", "-b", OTHER_ISSUE],
    &["pr", "review", "7", "--approve", "-b", OTHER_ISSUE],
    &["pr", "merge", "7", "-m", "-t", OTHER_ISSUE],
    &["release", "create", "v1", "-n", OTHER_ISSUE],
    &["release", "create", "v1", "--notes", OTHER_ISSUE],
    &["api", "graphql", "-f", MUTATION],
    &["repo", "delete", "--yes"],
    // It prints the person's token; only git may ask for it.
    &["auth", "git-credential", "get"],
];

impl Shell {
    fn with_dead_daemon() -> Self {
        let shell = Self::new();
        write_dead_connection_file(shell.root.path());
        let config = shell.root.path().join("config/gh");
        fs::create_dir(&config).unwrap();
        fs::write(
            config.join("config.yml"),
            "aliases:\n    bot-comment-alias: issue comment --repo example/project -b x\n",
        )
        .unwrap();
        shell
    }

    /// The exit code and the first line on stderr. `None` removes a variable.
    fn code(&self, cwd: &str, extra: &[(&str, Option<&str>)], args: &[&str]) -> (i32, String) {
        let at = |name: &str| self.root.path().join(name);
        let path = [at("shims"), at("bin"), "/usr/bin".into(), "/bin".into()];
        let mut command = Command::new("/bin/sh");
        command
            .env_clear()
            .args(["-c", "exec \"$0\" \"$@\""])
            .args(args)
            .current_dir(at(cwd))
            .env("HOME", at("home"))
            .env("XDG_CONFIG_HOME", at("config"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("AFT_GH_SHIMS_DIR", at("shims"))
            .env("AFT_GH_SHIM_STATE_DIR", at("state"))
            .env("AFT_STORAGE_DIR", at("storage"))
            .env("AFT_GH_SHIM_AUTOMATIC", "1")
            .env("AFT_GH_SHIM_CONNECTION_FILE", at("subc-connection.json"))
            .env("AFT_GH_SHIM_TICKET", "11111111111111111111111111111111")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        for (name, value) in extra {
            match value {
                Some(value) => command.env(
                    name,
                    value.replace("@ROOT", self.root.path().to_str().unwrap()),
                ),
                None => command.env_remove(name),
            };
        }
        let output = command.output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code().unwrap_or(-1), error)
    }

    fn gh(&self, cwd: &str, extra: &[(&str, Option<&str>)], args: &[&str]) -> i32 {
        let args = [&["gh"], args].concat();
        self.code(cwd, extra, &args).0
    }

    fn checkout(&self, name: &str, remotes: &[(&str, &[u8])]) {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = self.root.path().join(name);
        fs::create_dir(&dir).unwrap();
        let git = |args: &[&std::ffi::OsStr]| {
            let status = Command::new("git").current_dir(&dir).args(args).status();
            assert!(status.unwrap().success(), "{args:?}");
        };
        git(&["init".as_ref(), "-q".as_ref()]);
        for (remote, url) in remotes {
            let url = std::ffi::OsStr::from_bytes(url);
            git(&["remote".as_ref(), "add".as_ref(), remote.as_ref(), url]);
        }
    }
}

#[test]
fn no_write_to_a_bots_repository_reaches_the_persons_gh() {
    let shell = Shell::with_dead_daemon();
    shell.checkout("other", &[("origin", b"git@github.com:example/other.git")]);
    shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
    let commands = FROM_ELSEWHERE.iter().map(|args| ("other", args));
    let commands = commands.chain(IN_ITS_CHECKOUT.iter().map(|args| ("bots", args)));
    let mut wrong = Vec::new();
    for (cwd, args) in commands {
        for (mode, marks) in [("true", BY_SETTING), ("not set", &[][..])] {
            let code = shell.gh(cwd, marks, args);
            if code != REFUSED {
                wrong.push(format!("{mode}, in {cwd}: {code} gh {}", args.join(" ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn no_remote_of_a_bots_checkout_hides_it() {
    let shell = Shell::with_dead_daemon();
    let write = &["issue", "comment", "7", "-b", "x"];
    for (index, url) in [
        "git@github.com:example/project.git",
        "https://github.com/Example/Project",
        "ssh://git@github.com/example/project.git",
        "git@work:example/project.git",
        "https://x-access-token:abc@github.com/example/project.git",
        "https://user@github.com/example/project",
        "ssh://git@ssh.github.com:443/example/project.git",
        "ssh://git@github.com:22/example/project.git",
        "git@GitHub.com:example/project.git",
        "https://www.github.com/example/project",
        "org-12@github.com:example/project.git",
        "git+ssh://git@github.com/example/project.git",
        "ssh://github.com/example/project",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("c{index}");
        // The second remote has bytes that are no text.
        shell.checkout(
            &name,
            &[("origin", url.as_bytes()), ("usb", b"/mnt/caf\xe9")],
        );
        for marks in [BY_SETTING, &[][..]] {
            assert_eq!(shell.gh(&name, marks, write), REFUSED, "{url} {marks:?}");
        }
    }
    let git_dir = [("GIT_DIR", Some("@ROOT/c0/.git"))];
    assert_eq!(shell.gh("home", &git_dir, write), REFUSED);
}

#[test]
fn a_shell_that_looks_elsewhere_for_the_record_refuses_writes() {
    let shell = Shell::with_dead_daemon();
    let write = &["issue", "comment", "7", "-R", "example/project", "-b", "x"];
    let read = &["issue", "list", "-R", "example/project"];
    let state = ("AFT_GH_SHIM_STATE_DIR", None);
    for moved in [
        &[state, ("XDG_STATE_HOME", Some("@ROOT/elsewhere"))][..],
        &[
            state,
            ("HOME", Some("@ROOT/elsewhere")),
            ("GH_CONFIG_DIR", Some("@ROOT/config/gh")),
        ],
    ] {
        assert_eq!(shell.gh("home", moved, write), REFUSED, "{moved:?}");
        assert_eq!(shell.gh("home", moved, read), PERSON, "{moved:?}");
        let folder = ("AFT_GH_SHIM_AUTOMATIC_STATE_DIR", Some("@ROOT/state"));
        let marked = [moved, &[folder]].concat();
        assert_eq!(shell.gh("home", &marked, write), REFUSED);
        let other = &["issue", "comment", "7", "-R", "example/other", "-b", "x"];
        assert_eq!(shell.gh("home", &marked, other), PERSON);
    }
}

#[test]
fn a_worker_never_gets_the_persons_gh() {
    let shell = Shell::with_dead_daemon();
    let marks = [
        ("AFT_GH_SHIM_WORKER", Some("1")),
        ("AFT_GH_WORKER_WRITE_POLICY", Some("1")),
    ];
    for repository in ["example/project", "example/other"] {
        for args in [
            &["issue", "comment", "7", "-R", repository, "-b", "x"][..],
            &["issue", "list", "-R", repository],
            &["api", "user"],
        ] {
            for marks in [marks.to_vec(), [&marks[..], BY_SETTING].concat()] {
                assert_eq!(shell.gh("home", &marks, args), REFUSED, "{args:?}");
            }
        }
    }
}

#[test]
fn what_has_nothing_to_do_with_a_bot_still_runs_as_the_person() {
    let shell = Shell::with_dead_daemon();
    shell.checkout("other", &[("origin", b"git@github.com:example/other.git")]);
    shell.checkout("alias", &[("origin", b"git@work:example/other.git")]);
    shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
    let elsewhere = [("GH_REPO", Some("example/other"))];
    for (cwd, extra, args) in [
        (
            "other",
            &[][..],
            &["issue", "comment", "7", "-b", "see example/project#7"][..],
        ),
        ("other", &[], &["pr", "merge", "7", "--squash"]),
        (
            "other",
            &[],
            &[
                "api",
                "-H",
                HEADER,
                "repos/example/other/issues/7/comments",
                "-f",
                "body=x",
            ],
        ),
        ("other", &[], &["api", "user/repos", "-f", "name=x"]),
        (
            "other",
            &[],
            &["api", "graphql", "-f", "query={viewer{login}}"],
        ),
        ("other", &[], &["gist", "create", "notes.md"]),
        ("other", &[], &["some-extension", "x"]),
        ("alias", &[], &["issue", "comment", "7", "-b", "x"]),
        ("home", &[], &["repo", "create", "example/new", "--private"]),
        ("home", &elsewhere, &["api", "graphql", "-f", MUTATION]),
        ("bots", &elsewhere, &["issue", "comment", "7", "-b", "x"]),
        (
            "bots",
            &[],
            &["issue", "comment", "7", "-b", "x", "-R", "example/other"],
        ),
        ("bots", &[], &["discussion", "list"]),
        ("bots", &[], &["discussion", "view", "7"]),
    ] {
        assert_eq!(shell.gh(cwd, extra, args), PERSON, "in {cwd}: {args:?}");
    }
}

/// `gh auth setup-git` makes git ask `gh` when it fetches or pushes over HTTPS.
#[test]
fn git_gets_its_credentials_in_a_bots_checkout() {
    let shell = Shell::with_dead_daemon();
    shell.checkout("bots", &[("origin", b"https://github.com/example/project")]);
    let fill = "printf 'protocol=https\\nhost=github.com\\n\\n' | git -c credential.helper= -c 'credential.helper=!gh auth git-credential' credential fill";
    let (_, error) = shell.code("bots", &[], &["/bin/sh", "-c", fill]);
    assert!(!error.contains("gh-shim"), "{error}");
    assert!(error.contains("warning"), "the person's gh ran: {error}");
}

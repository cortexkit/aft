//! Every flag and every spelling of an address, without a list of the commands
//! that use them: a write that names or lies in a repository with a bot must
//! never go to the person's `gh`. The table with real commands is in
//! `crates/aft/tests/gh_shim/automatic_targets.rs`.

use super::super::speech_policy_tests::Env;
use super::super::{REPO_VALUE_FLAGS, VALUE_FLAGS};
use super::tests::*;
use super::*;

/// Flags of newer versions of `gh`, and some that exist in no version.
const OTHER_FLAGS: &[&str] = &[
    "--approve",
    "--add-blocked-by",
    "--blocked-by",
    "--branch-repo",
    "--brand-new",
    "--duplicate-of",
    "--field",
    "--input",
    "--notes",
    "--parent",
    "--raw-field",
    "--target",
    "-Z",
    "-f",
    "-n",
    "-w",
];
const OTHER_LINK: &str = "https://github.com/example/other/issues/9";

fn flags() -> impl Iterator<Item = &'static str> {
    [VALUE_FLAGS, REPO_VALUE_FLAGS, OTHER_FLAGS]
        .into_iter()
        .flatten()
        .copied()
}

fn checkout(url: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("git")
        .current_dir(dir.path())
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(status.success());
    set_origin(dir.path(), url);
    dir
}

fn set_origin(dir: &Path, url: &str) {
    let text = format!(
        "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = \"{url}\"\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
    );
    fs::write(dir.join(".git/config"), text).unwrap();
}

/// Every address of a repository that `gh` takes for one on github.com, and
/// those behind a host name of the user's SSH configuration.
fn addresses(repository: &str) -> Vec<String> {
    let mut addresses = Vec::new();
    for host in [
        "github.com",
        "GitHub.com",
        "www.github.com",
        "ssh.github.com",
        "github.com.",
        "foo.github.com",
        "work",
    ] {
        for user in ["", "git@", "org-12@", "x-access-token:abc@"] {
            for end in ["", ".git", "/"] {
                for scheme in ["https", "http", "ssh", "git", "git+ssh", "HTTPS"] {
                    for port in ["", ":443"] {
                        addresses.push(format!("{scheme}://{user}{host}{port}/{repository}{end}"));
                    }
                }
                if user != "x-access-token:abc@" {
                    addresses.push(format!("{user}{host}:{repository}{end}"));
                }
            }
        }
    }
    addresses
}

#[test]
fn a_repository_with_a_bot_behind_any_flag_is_noticed() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let other = checkout("git@github.com:example/other.git");
    for flag in flags() {
        for name in [
            REPO,
            "Example/Project",
            "GitHub.com/example/project",
            "https://github.com/example/project/issues/7",
            "https://www.github.com/example/project/pull/7#discussion_r1",
            "https://github.com/example/project/discussions/7",
        ] {
            let attached = format!("{flag}={name}");
            let joined = format!("{flag}{name}");
            let mut commands = vec![
                os(&["issue", "comment", flag, name, "-b", "x"]),
                os(&["pr", "merge", "7", "-R", OTHER_REPO, flag, name]),
                os(&["issue", "edit", "7", &attached]),
            ];
            if flag.len() == 2 {
                commands.push(os(&["issue", "edit", "7", &joined]));
            }
            for command in commands {
                assert_ne!(
                    computer.route(&command, other.path()),
                    "plain",
                    "{command:?}"
                );
            }
        }
        // Without such a name, nothing changes there.
        let command = os(&["issue", "edit", "7", flag, OTHER_LINK]);
        let harmless = !matches!(flag, "-R" | "--repo");
        assert_eq!(
            computer.route(&command, other.path()) == "plain",
            harmless,
            "{command:?}"
        );
    }
}

#[test]
fn no_flag_takes_a_command_out_of_a_bots_checkout() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let own = checkout("git@github.com:example/project.git");
    let route = |args: &[&str]| computer.route(&os(args), own.path());
    for flag in flags().filter(|flag| !matches!(*flag, "-R" | "--repo")) {
        assert_ne!(
            route(&["issue", "edit", "7", flag, OTHER_LINK]),
            "plain",
            "{flag}"
        );
        assert_ne!(
            route(&["issue", "comment", flag, OTHER_LINK]),
            "plain",
            "{flag}"
        );
        // `-R` may be the value of the flag in front of it.
        if !matches!(flag, "--approve" | "-w") {
            let command = ["pr", "comment", "7", flag, "-R", OTHER_REPO];
            assert_ne!(route(&command), "plain", "{flag}");
        }
    }
    for command in [
        &["issue", "comment", "7", "-b", "x", "-R", OTHER_REPO][..],
        &["issue", "comment", "7", "-b", "x", "--repo=example/other"],
        &["pr", "review", "7", "--approve", "-R", OTHER_REPO],
        &["-R", OTHER_REPO, "issue", "comment", "7", "-b", "x"],
    ] {
        assert_eq!(route(command), "plain", "{command:?}");
    }
    // `gh repo` and extensions don't read the variable, so it frees nothing.
    let _repo = Env::set("GH_REPO", Some(OsStr::new(OTHER_REPO)));
    assert_eq!(route(&["issue", "comment", "7", "-b", "x"]), "plain");
    assert_eq!(
        route(&["api", "graphql", "-f", "query=mutation{a}"]),
        "plain"
    );
    assert_eq!(
        route(&["repo", "edit", OTHER_REPO, "--homepage", "x"]),
        "plain"
    );
    assert_ne!(route(&["repo", "delete", "--yes"]), "plain");
    assert_ne!(route(&["some-extension"]), "plain");
}

#[test]
fn every_flag_of_gh_api_can_stand_before_the_endpoint() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let other = checkout("git@github.com:example/other.git");
    let nowhere = tempfile::tempdir().unwrap();
    for flag in [
        "--cache",
        "--field",
        "--header",
        "--hostname",
        "--input",
        "--jq",
        "--method",
        "--preview",
        "--raw-field",
        "--template",
        "-F",
        "-H",
        "-X",
        "-f",
        "-p",
        "-q",
        "-t",
        "--brand-new",
        "-Z",
    ] {
        for endpoint in [
            "repos/example/project/issues/7/comments",
            "/repos/Example/Project/git/refs/heads/x",
            "https://api.github.com/repos/example/project/issues/7/comments",
            "repos/example/project?x=1",
            "repos/example/pro%6Aect/issues",
            "repos/x/../example/project/issues",
            "orgs/example/teams/t/repos/example/project",
            "repositories/12345/issues/7/comments",
            "graphql",
        ] {
            let command = os(&["api", flag, "a: b", endpoint, "-X", "POST"]);
            for cwd in [other.path(), nowhere.path()] {
                assert_ne!(computer.route(&command, cwd), "plain", "{command:?}");
            }
        }
        if flag.contains("brand") || flag == "-Z" {
            continue;
        }
        for endpoint in [
            "repos/example/other/issues",
            "user/repos",
            "repos/{owner}/{repo}/issues",
        ] {
            let command = os(&["api", flag, "a: b", endpoint, "-X", "POST"]);
            assert_eq!(
                computer.route(&command, other.path()),
                "plain",
                "{command:?}"
            );
        }
    }
}

#[test]
fn every_spelling_of_the_bots_repository_is_read_or_refused() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let dir = checkout("git@github.com:example/project.git");
    let write = os(&["issue", "comment", "7", "-b", "x"]);
    // Git itself reads every 37th address back. The number shares no factor
    // with the sizes of the lists in `addresses`, so each entry of them gets a turn.
    let origin = |index: usize, url: &str| {
        let by_git = index % 37 == 0;
        if by_git {
            set_origin(dir.path(), url);
        }
        target::ORIGIN_FOR_TEST.set((!by_git).then(|| (dir.path().into(), url.into())));
    };
    for (index, url) in addresses(REPO).into_iter().enumerate() {
        origin(index, &url);
        let github = !url.contains("work");
        let expected = if github { "governed" } else { "refused" };
        assert_eq!(computer.route(&write, dir.path()), expected, "{url}");
        let named = computer.route(&comment_on(&url), Path::new("/"));
        assert_eq!(named, expected, "-R {url}");
        let _repo = Env::set("GH_REPO", Some(OsStr::new(&url)));
        assert_eq!(
            computer.route(&write, Path::new("/")),
            expected,
            "GH_REPO={url}"
        );
    }
    for (index, url) in addresses(OTHER_REPO).into_iter().enumerate() {
        origin(index, &url);
        assert_eq!(computer.route(&write, dir.path()), "plain", "{url}");
    }
    target::ORIGIN_FOR_TEST.set(None);
    // A folder is no repository on github.com, whatever its name is.
    for folder in ["/srv/mirror", "../mirror/copy"] {
        let text = format!(
            "[remote \"upstream\"]\n\turl = {folder}\n[remote \"origin\"]\n\turl = git@github.com:{REPO}\n"
        );
        fs::write(dir.path().join(".git/config"), text).unwrap();
        assert_eq!(computer.route(&write, dir.path()), "governed", "{folder}");
    }
    // Git can't read this one, so nobody knows whose it is.
    fs::write(dir.path().join(".git/config"), "[broken").unwrap();
    assert_eq!(computer.route(&write, dir.path()), "refused");
    // Where these write to is clear, so nobody is told to name a repository.
    let clear = [
        &["api", "repos/example/other/issues", "-f", "title=x"][..],
        &["gist", "create", "x"],
    ];
    for command in clear {
        assert_eq!(computer.route(&os(command), dir.path()), "governed");
    }
    // These ignore `GH_REPO`, so naming a repository there wouldn't help.
    for command in [&["some-extension"][..], &["repo", "delete", "--yes"]] {
        assert_eq!(computer.route(&os(command), dir.path()), "governed");
    }
    set_origin(dir.path(), "git@work:example/project.git");
    for command in clear {
        assert_eq!(computer.route(&os(command), dir.path()), "governed");
    }
}

#[test]
fn a_write_without_a_readable_repository_says_how_to_name_it() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let text = |args: &[&str], cwd: &Path| match route(&os(args), &computer.fixture.paths, cwd) {
        Some(Route::Refused(text)) => text,
        _ => panic!("{args:?}"),
    };
    let alias = checkout("git@work:example/project.git");
    assert_eq!(
        text(&["issue", "comment", "7", "-b", "x"], alias.path()),
        "AFT can't tell which repository `issue comment` would write to, and it may be one with a GitHub bot. Nothing was sent. Name the repository and run it again: GH_REPO=example/project."
    );
    let mutation = ["api", "graphql", "-f", "query=mutation{a}"];
    assert_eq!(
        text(&mutation, Path::new("/")),
        "AFT can't tell which repository `api:POST:/graphql` would write to, and it may be one with a GitHub bot. Nothing was sent. Name the repository and run it again: GH_REPO=owner/name."
    );
    for (repository, expected) in [(REPO, "governed"), (OTHER_REPO, "plain")] {
        let _repo = Env::set("GH_REPO", Some(OsStr::new(repository)));
        assert_eq!(computer.route(&os(&mutation), Path::new("/")), expected);
        assert_eq!(
            computer.route(&os(&["issue", "comment", "7", "-b", "x"]), alias.path()),
            expected
        );
    }
    let naming = "query=mutation{a(input:{repositoryNameWithOwner:\"Example/Project\"}){b}}";
    let _repo = Env::set("GH_REPO", Some(OsStr::new(OTHER_REPO)));
    let route = computer.route(&os(&["api", "graphql", "-f", naming]), Path::new("/"));
    assert_eq!(route, "governed", "the text names the bot's repository");
}

#[test]
fn an_alias_counts_as_the_command_it_stands_for() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let config = tempfile::tempdir().unwrap();
    let _config = Env::set("GH_CONFIG_DIR", Some(config.path().as_os_str()));
    fs::write(
        config.path().join("config.yml"),
        "aliases:\n    say: issue comment --repo example/project\n    twice: say\n    \"issue say\": 'issue comment -R $1 7'\n    script: '!gh pr merge 7 -R example/project'\n    long: |-\n        issue comment\n        -R example/project\n    script2: |-\n        !gh pr view \"$1\" |\n        jq .\n    odd: &x pr list\n    odd2: &y pr merge -R example/project\n    harmless: issue comment -R example/other\n    ask: api graphql -f query=mutation{a}\n",
    )
    .unwrap();
    let route = |args: &[&str]| computer.route(&os(args), Path::new("/"));
    for (args, expected) in [
        (&["say", "7", "-b", "x"][..], "governed"),
        (&["twice", "7"], "governed"),
        (&["issue", "say", REPO], "governed"),
        (&["issue", "say", OTHER_REPO], "plain"),
        (&["script"], "governed"),
        (&["long", "7"], "governed"),
        (&["script2", "7"], "plain"),
        (&["odd"], "plain"),
        (&["odd2"], "governed"),
        (&["harmless", "7"], "plain"),
        (&["ask"], "refused"),
        (&["no-alias"], "plain"),
    ] {
        assert_eq!(route(args), expected, "{args:?}");
    }
    fs::write(config.path().join("config.yml"), "aliases: [\n").unwrap();
    assert_eq!(route(&["say", "7"]), "governed", "it may be an alias");
    assert_eq!(run_command(&comment_on(OTHER_REPO)), untouched());
}

/// `gh` lets short flags share one dash, so a method or a field can hide
/// behind `-i`.
#[test]
fn an_api_write_with_joined_short_flags_is_a_write() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let other = checkout("git@github.com:example/other.git");
    const PATH: &str = "repos/example/project/issues/7/comments";
    for write in [
        &["api", "-iX", "DELETE", PATH][..],
        &["api", "-iXDELETE", PATH],
        &["api", "-iX=DELETE", PATH],
        &["api", "-iiXDELETE", PATH],
        &["api", PATH, "-if", "body=x"],
        &["api", PATH, "-ifbody=x"],
        &["api", PATH, "-iF", "body=x"],
        &["api", PATH, "-Zf", "body=x"],
    ] {
        let command = os(write);
        assert!(api_rules::api_invocation_writes(&command), "{command:?}");
        assert_ne!(
            computer.route(&command, other.path()),
            "plain",
            "{command:?}"
        );
    }
    for read in [
        &["api", "-i", PATH][..],
        &["api", "-iXGET", PATH],
        &["api", "-iq.[].body", PATH],
        &["api", "-HAccept: text/plain", "--paginate=false", PATH],
        &["api", "--jq=.[].body", "--cache=1h", PATH, "--slurp"],
        &["api", PATH, "-t", "-iXDELETE"],
    ] {
        let command = os(read);
        assert!(!api_rules::api_invocation_writes(&command), "{command:?}");
    }
}

/// `gh` fills one placeholder from the checkout and keeps the other part.
#[test]
fn an_endpoint_with_one_placeholder_shows_no_target() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let sibling = checkout("git@github.com:example/other.git");
    for endpoint in [
        "repos/{owner}/project/issues",
        "repos/:owner/project/issues",
        "repos/{owner}x/{repo}/issues",
    ] {
        let command = os(&["api", endpoint, "-f", "title=x"]);
        assert_ne!(
            computer.route(&command, sibling.path()),
            "plain",
            "{command:?}"
        );
    }
    let command = os(&["api", "repos/{owner}/{repo}/issues", "-f", "title=x"]);
    assert_eq!(computer.route(&command, sibling.path()), "plain");
    // `GH_REPO` fills it, too, so it doesn't prove another target.
    let _repo = Env::set("GH_REPO", Some(OsStr::new(OTHER_REPO)));
    let route = |endpoint: &str| {
        let command = os(&["api", endpoint, "-f", "title=x"]);
        computer.route(&command, Path::new("/"))
    };
    assert_eq!(route("repos/{owner}/project/issues"), "governed");
    assert_eq!(route("repos/:owner/project/issues"), "governed");
    assert_eq!(route("repos/{owner}/third/issues"), "plain");
    assert_eq!(route("repos/{owner}/{repo}/issues"), "plain");
}

/// Reads whose name can be the value of a flag, and the write behind it.
const HIDDEN: &[&[&str]] = &[
    &["issue", "-b", "view", "comment", "7"],
    &["issue", "--body", "list", "comment", "7"],
    &["pr", "-b", "list", "merge", "7", "--squash"],
    &["pr", "-t", "view", "create", "-b", "x"],
    &["release", "-n", "view", "create", "v1"],
    &["repo", "-d", "view", "edit", REPO],
    &["label", "-d", "list", "create", "x"],
    &["workflow", "-f", "list", "run", "ci.yml"],
    &["run", "-j", "view", "rerun", "1"],
    &["variable", "-b", "list", "set", "NAME"],
    &["cache", "-k", "list", "delete", "1"],
    &["extension", "-x", "list", "install", "a/gh-b"],
    &["project", "--title", "list", "create"],
    &["repo", "deploy-key", "-t", "list", "delete", "7"],
    &["repo", "autolink", "-x", "view", "create", "A", "b"],
    &["auth", "-u", "status", "token"],
    &["config", "-h", "get", "set", "pager", "cat"],
    &["issue", "--", "view", "comment", "7"],
];

/// The list built into AFT, as a command finds it.
fn built_in(computer: &Automatic) -> Manifest {
    list_in_force(&computer.fixture.paths).unwrap()
}

#[test]
fn a_flag_in_front_of_the_subcommand_never_makes_a_read() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let manifest = built_in(&computer);
    let refused = |args: &[OsString]| {
        matches!(
            classify(args, &manifest, "linux"),
            Classification::Unclassified
        )
    };
    for words in HIDDEN {
        let nested = matches!(words[1], "deploy-key" | "autolink");
        let mut spellings = vec![os(words)];
        for flag in [
            &["-R", REPO][..],
            &["--repo=example/project"],
            &["--hostname", "github.com"],
        ] {
            spellings.push(os(&[words, flag].concat()));
            spellings.push(os(&[&words[..1], flag, &words[1..]].concat()));
        }
        for command in spellings {
            assert!(!is_unbound_safe(&command), "{command:?}");
            assert!(refused(&command), "{command:?}");
            // A nested command is refused by its group alone.
            let native = native_commands::refuse_native(&command);
            assert!(nested || native.is_some(), "{command:?}");
        }
    }
    let endpoint = "repos/example/project/issues";
    assert!(refused(&os(&["-b", "help", "issue", "comment", "7"])));
    assert!(refused(&os(&[
        "-q", "issue", "api", endpoint, "-f", "title=x"
    ])));
}

#[test]
fn a_flag_in_front_of_the_subcommand_never_reaches_the_persons_gh() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let own = checkout("git@github.com:example/project.git");
    let config = tempfile::tempdir().unwrap();
    let _config = Env::set("GH_CONFIG_DIR", Some(config.path().as_os_str()));
    let aliases = "aliases:\n    say: issue comment -R example/project\n    \"issue say\": issue comment -R example/project\n";
    fs::write(config.path().join("config.yml"), aliases).unwrap();
    for words in HIDDEN {
        assert_ne!(computer.route(&os(words), own.path()), "plain", "{words:?}");
        let named = os(&[words, &["-R", REPO][..]].concat());
        let route = computer.route(&named, Path::new("/"));
        assert_ne!(route, "plain", "{named:?}");
    }
    let endpoint = "repos/example/project/issues";
    for command in [
        &["-q", "issue", "api", endpoint, "-f", "title=x"][..],
        &["issue", "-x", "y", "say", "7"],
        &["-x", "y", "say", "7"],
    ] {
        let route = computer.route(&os(command), Path::new("/"));
        assert_ne!(route, "plain", "{command:?}");
    }
}

/// The usual places of a flag stay what they were.
#[test]
fn a_flag_behind_the_subcommand_changes_nothing() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let manifest = built_in(&computer);
    let class = |args: &[&str]| match classify(&os(args), &manifest, "linux") {
        Classification::Mechanical => "read",
        Classification::Governed { .. } => "bot",
        Classification::Admin { .. } => "person",
        Classification::Unclassified | Classification::Destructive => "refused",
    };
    for (args, expected, safe) in [
        (&["issue", "view", "-b", "comment", "7"][..], "read", true),
        (&["issue", "-R", REPO, "view", "7"], "read", true),
        (
            &["issue", "--repo", REPO, "comment", "7", "-b", "view"],
            "bot",
            false,
        ),
        (
            &["issue", "--repo=example/project", "list", "--web"],
            "read",
            true,
        ),
        (&["issue", "comment", "7", "-b", "view"], "bot", false),
        (
            &["pr", "merge", "7", "-b", "list", "--squash"],
            "person",
            false,
        ),
        (&["run", "-R", REPO, "rerun", "1"], "bot", false),
        (&["cache", "--ref=refs/heads/main", "list"], "read", true),
        (&["completion", "-s", "zsh"], "refused", true),
        (&["browse", "--no-browser", "7"], "refused", true),
        (&["repo", "deploy-key", "list", "-w"], "refused", true),
        (&["repo", "deploy-key", "-R", REPO, "list"], "refused", true),
        (
            &["repo", "deploy-key", "add", "-t", "list", "a"],
            "refused",
            false,
        ),
    ] {
        let found = (class(args), is_unbound_safe(&os(args)));
        assert_eq!(found, (expected, safe), "{args:?}");
    }
}

/// `gh` accepts `-F` with the file joined to it. What follows is an argument of
/// its own.
#[test]
fn a_joined_body_file_leaves_the_next_argument_alone() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let manifest = built_in(&computer);
    let note = computer.root().join("a=note.md");
    fs::write(&note, "text").unwrap();
    let plain = computer.root().join("note.md");
    fs::write(&plain, "text").unwrap();
    let (note, plain) = (note.to_str().unwrap(), plain.to_str().unwrap());
    let joined = [
        format!("-F{plain}"),
        format!("-F{note}"),
        format!("-F={plain}"),
        format!("--body-file={note}"),
    ];
    let request = |args: &[&str]| {
        let args = os(args);
        let class = classify(&args, &manifest, "linux");
        let Classification::Governed { tuple, canonical } = class else {
            panic!("{args:?}");
        };
        canonicalize_governed(&args, &tuple, &canonical, manifest.manifest_version)
    };
    let mut files = vec![vec!["-F", plain], vec!["--body-file", note]];
    files.extend(joined.iter().map(|file| vec![file.as_str()]));
    for file in &files {
        let with = |before: &[&str], after: &[&str]| {
            let args = [before, &["-R", REPO], file, after].concat();
            request(&args).unwrap_or_else(|error| panic!("{args:?}: {error:?}"))
        };
        let review = with(&["pr", "review", "7"], &["--approve"]);
        assert_eq!(review.body["event"], "APPROVE", "{file:?}");
        assert_eq!(review.body["body"], "text");
        let comment = with(&["issue", "comment", "7"], &["--edit-last"]);
        assert!(comment.edit_last, "{file:?}");
        for before in [
            &["issue", "create"][..],
            &["pr", "edit", "7"],
            &["issue", "edit", "7"],
        ] {
            let body = with(before, &["--title", "t"]).body;
            assert_eq!(
                (&body["title"], &body["body"]),
                (&json!("t"), &json!("text"))
            );
        }
    }
    // Other joined values are refused, so nothing is dropped behind them.
    for args in [
        &[
            "pr",
            "create",
            "-B",
            "main",
            "-H",
            "b",
            "-R",
            REPO,
            &files[2][0],
            "-t",
            "t",
        ][..],
        &["issue", "comment", "7", "-R", REPO, "-bText", "--edit-last"],
        &["pr", "review", "7", "-R", REPO, "-bText", "--approve"],
        &[
            "issue",
            "close",
            "7",
            "-R",
            REPO,
            "-cText",
            "--reason",
            "completed",
        ],
        &["issue", "create", "-R", REPO, "-tTitle", "--body", "x"],
        &["pr", "edit", "7", "-R", REPO, "-tTitle", "--body", "x"],
    ] {
        assert!(request(args).is_err(), "{args:?}");
    }
}

#[test]
fn a_read_in_a_bots_checkout_runs_at_once() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let own = checkout("git@github.com:example/project.git");
    let config = tempfile::tempdir().unwrap();
    let _config = Env::set("GH_CONFIG_DIR", Some(config.path().as_os_str()));
    let aliases = "aliases:\n    co: pr checkout\n    land: pr merge --squash\n";
    fs::write(config.path().join("config.yml"), aliases).unwrap();
    let route = |args: &[&str]| computer.route(&os(args), own.path());
    for args in [
        &["issue", "list"][..],
        &["pr", "checkout", "7"],
        &["co", "7"],
        &["co", "--help"],
        &["pr", "create", "--help"],
        &["pr", "merge", "7", "-h"],
        &["api", "--help"],
        &["issue", "--help"],
        &["status"],
        &["browse", "-n"],
        &["config", "get", "pager"],
        &["alias", "list"],
        &["repo", "set-default", "--view"],
        &["project", "item-list", "1"],
        &["api", "repos/example/project/pulls"],
    ] {
        assert_eq!(route(args), "plain", "{args:?}");
    }
    for args in [
        &["land", "7"][..],
        &["issue", "comment", "7", "-b", "--help"],
        &["issue", "comment", "7", "--body", "-h"],
        &["pr", "merge", "7", "--squash", "-t", "--help"],
        &["issue", "close", "7", "--comment", "--help"],
        &["issue", "comment", "7", "-b", "x", "--", "--help"],
        &["some-extension", "--help"],
        &["repo", "set-default", "example/other"],
        &["browse"],
        &["auth", "token"],
        &["auth", "status"],
    ] {
        assert_ne!(route(args), "plain", "{args:?}");
    }
    let _worker = Env::set(
        crate::gh_shim_paths::GH_SHIM_WORKER_ENV,
        Some(OsStr::new("1")),
    );
    assert_ne!(
        route(&["issue", "list"]),
        "plain",
        "a worker reads as the bot"
    );
}

#[test]
fn work_elsewhere_is_possible_from_a_bots_checkout() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let own = checkout("git@github.com:example/project.git");
    let route = |args: &[&str]| computer.route(&os(args), own.path());
    for args in [
        &["issue", "create", "-t", "t", "-F", "-", "-R", "big/x"][..],
        &[
            "issue",
            "create",
            "-t",
            "t",
            "--body-file",
            "-",
            "--repo",
            "big/x",
        ],
        &["run", "rerun", "1", "--failed", "-R", "big/x"],
        &["run", "rerun", "1", "--debug", "-R", "big/x"],
        &[
            "pr",
            "comment",
            "7",
            "-b",
            "x",
            "--edit-last",
            "-R",
            "big/x",
        ],
        &["pr", "review", "7", "-b", "x", "--comment", "-R", "big/x"],
        &["pr", "merge", "7", "--disable-auto", "-R", "big/x"],
        &["release", "create", "v1", "--latest", "-R", "big/x"],
        &["release", "create", "v1", "--verify-tag", "-R", "big/x"],
        &["pr", "create", "--fill-first", "-R", "big/x"],
        &["cache", "delete", "--all", "-R", "big/x"],
        &["issue", "comment", "7", "-Rbig/x", "-b", "x"],
        &["discussion", "create", "-R", "big/x", "-t", "t", "-b", "b"],
    ] {
        assert_eq!(route(args), "plain", "{args:?}");
    }
    let unclear: &[&[&str]] = &[
        &["pr", "merge", "7", "--squash", "-d", "-R", "big/x"],
        // Here, unlike in a review, it takes a value.
        &["pr", "close", "--comment", "-R", "big/x"],
        &["issue", "comment", "7", "-b", "-Really?"],
        &["issue", "comment", "7", "-b", "-Rbig/x"],
    ];
    for args in unclear {
        assert_eq!(route(args), "governed", "{args:?}");
    }
    // The approved words name the repository, and following them works.
    let links: &[(&[&str], &str)] = &[
        (
            &[
                "issue",
                "comment",
                "https://github.com/big/x/issues/7",
                "-b",
                "x",
            ],
            "issue comment",
        ),
        (
            &[
                "pr",
                "comment",
                "-w",
                "https://github.com/big/x/pull/7",
                "-b",
                "x",
            ],
            "pr comment",
        ),
        (
            &["api", "repos/big/x/issues/7/comments", "-f", "body=x"],
            "api:POST:/repos/big/x/issues/7/comments",
        ),
    ];
    for (args, command) in links {
        let Some(Route::Refused(text)) =
            super::route(&os(args), &computer.fixture.paths, own.path())
        else {
            panic!("{args:?}");
        };
        assert_eq!(text, format!("AFT can't tell which repository `{command}` would write to, and it may be one with a GitHub bot. Nothing was sent. Name the repository and run it again: GH_REPO=big/x."));
    }
    // A link that can be the value of a flag is no target: following such
    // advice would write to #7 of the wrong repository.
    for args in [
        &[
            "issue",
            "close",
            "7",
            "--duplicate-of",
            "https://github.com/big/x/issues/9",
        ][..],
        &[
            "issue",
            "create",
            "-t",
            "t",
            "--parent",
            "https://github.com/big/x/issues/9",
        ],
        &[
            "pr",
            "merge",
            "7",
            "-m",
            "-t",
            "https://github.com/big/x/pull/9",
        ],
    ] {
        assert_eq!(route(args), "governed", "{args:?}");
    }
    let _repo = Env::set("GH_REPO", Some(OsStr::new("big/x")));
    for args in unclear.iter().chain(links.iter().map(|(args, _)| args)) {
        assert_eq!(route(args), "plain", "{args:?}");
    }
    assert_eq!(
        route(&["discussion", "create", "-t", "t", "-b", "b"]),
        "plain"
    );
}

/// `gh` takes the original repository there, but these commands don't act on it.
#[test]
fn a_forks_checkout_names_the_repository_that_a_command_acts_on() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let fork = checkout("git@github.com:me/project.git");
    let remotes = "[remote \"origin\"]\n\turl = git@github.com:me/project.git\n[remote \"upstream\"]\n\turl = git@github.com:example/project.git\n";
    fs::write(fork.path().join(".git/config"), remotes).unwrap();
    let text = |args: &[&str]| match route(&os(args), &computer.fixture.paths, fork.path()) {
        Some(Route::Refused(text)) => text,
        Some(Route::Governed(_)) => "governed".to_string(),
        _ => "plain".to_string(),
    };
    for args in [
        &["gist", "create", "a"][..],
        &["repo", "create", "me/new", "--private"],
        &["api", "user/repos", "-f", "name=x"],
        &["auth", "refresh"],
        &["some-extension"],
    ] {
        assert_eq!(text(args), "governed", "{args:?}");
    }
    let own: &[&[&str]] = &[
        &["repo", "sync", "me/project"],
        &["repo", "edit", "me/project", "--homepage", "x"],
        &["repo", "delete", "--yes", "me/project"],
        &["api", "repos/me/project/issues", "-f", "title=x"],
    ];
    for args in own {
        let text = text(args);
        assert!(
            text.ends_with("run it again: GH_REPO=me/project."),
            "{args:?}: {text}"
        );
    }
    for args in [&["issue", "comment", "7", "-b", "x"][..], &["repo", "sync"]] {
        let text = text(args);
        assert!(
            text.contains("would act on example/project, which has a bot"),
            "{args:?}: {text}"
        );
    }
    let _repo = Env::set("GH_REPO", Some(OsStr::new("me/project")));
    for args in own {
        assert_eq!(text(args), "plain", "{args:?}");
    }
}

/// `gh` then takes the repository of the checkout, not the one before.
#[test]
fn an_empty_last_repository_flag_names_nothing() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let own = checkout("git@github.com:example/project.git");
    let empties: &[&[&str]] = &[&["--repo="], &["-R="], &["-R", ""], &["--repo", ""]];
    for empty in empties {
        let command = [
            &["issue", "comment", "7", "-R", OTHER_REPO],
            *empty,
            &["-b", "x"],
        ]
        .concat();
        let route = || computer.route(&os(&command), own.path());
        assert_eq!(route(), "refused", "{command:?}");
        for (repository, expected) in [(OTHER_REPO, "plain"), (REPO, "governed")] {
            let _repo = Env::set("GH_REPO", Some(OsStr::new(repository)));
            assert_eq!(route(), expected, "{command:?}");
        }
    }
}

/// These flags take a repository without its owner, which another flag names.
#[test]
fn a_bots_repository_without_its_owner_is_noticed() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let other = checkout("git@github.com:example/other.git");
    let route = |args: &[&str]| computer.route(&os(args), other.path());
    for args in [
        &[
            "project", "link", "1", "--owner", "example", "--repo", "project",
        ][..],
        &[
            "project",
            "unlink",
            "1",
            "--owner",
            "example",
            "--repo=Project",
        ],
        &["project", "link", "1", "--owner", "example", "-Rproject"],
        &[
            "secret",
            "set",
            "K",
            "--org",
            "example",
            "--repos",
            "a,project",
            "-b",
            "v",
        ],
        &[
            "secret", "set", "K", "--org", "example", "-r", "project", "-b", "v",
        ],
        &[
            "variable",
            "set",
            "K",
            "--org",
            "example",
            "--repos=project",
            "-b",
            "v",
        ],
    ] {
        assert_ne!(route(args), "plain", "{args:?}");
    }
    for args in [
        &[
            "project", "link", "1", "--owner", "example", "--repo", "other",
        ][..],
        &["project", "create", "--title", "project"],
        &["secret", "set", "project", "-b", "v"],
        &[
            "secret", "set", "K", "--org", "example", "--repos", "a,b", "-b", "v",
        ],
        &["issue", "create", "-t", "project", "-b", "project"],
    ] {
        assert_eq!(route(args), "plain", "{args:?}");
    }
    let _repo = Env::set("GH_REPO", Some(OsStr::new(REPO)));
    assert_ne!(
        route(&["project", "link", "1", "--owner", "example"]),
        "plain"
    );
    assert_eq!(route(&["project", "create", "--title", "x"]), "plain");
}

#[test]
fn a_long_address_is_read_at_its_beginning() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let other = checkout("git@github.com:example/other.git");
    let route = |args: &[&str]| computer.route(&os(args), other.path());
    let long = "x".repeat(2_100);
    let escapes = "%20".repeat(900);
    for tail in [
        format!("?a={long}"),
        format!("/{long}"),
        format!("/{escapes}"),
    ] {
        let link = format!("https://github.com/example/project/issues/7{tail}");
        let joined = format!("-b{link}");
        let endpoint = format!("repos/example/project/contents/a{tail}");
        let free = format!("repos/example/other/contents/a{tail}");
        assert_ne!(route(&["issue", "comment", &link, "-b", "x"]), "plain");
        assert_ne!(route(&["issue", "comment", "7", &joined]), "plain");
        assert_ne!(route(&["api", "-X", "PUT", &endpoint]), "plain");
        assert_eq!(route(&["api", "-X", "PUT", &free]), "plain");
    }
    let text = "word ".repeat(1_000);
    assert_eq!(route(&["issue", "comment", "7", "-b", &text]), "plain");
    let switch = "--allow-escape-sequences";
    let write = ["api", switch, "repos/example/other/issues", "-f", "title=x"];
    assert_eq!(route(&write), "plain");
}

/// The audit line of the operator bypass names what `gh` acts on.
#[test]
fn the_last_repository_flag_counts() {
    let last = |args: &[&str]| repo_scope::explicit_repo(&os(args));
    assert_eq!(last(&["-R", "a/a", "x", "-R", "b/b"]).unwrap(), "b/b");
    assert_eq!(last(&["--repo=a/a", "-R=b/b"]).unwrap(), "b/b");
    assert_eq!(last(&["x"]), None);
}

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
    for url in addresses(REPO) {
        set_origin(dir.path(), &url);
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
    for url in addresses(OTHER_REPO) {
        set_origin(dir.path(), &url);
        assert_eq!(computer.route(&write, dir.path()), "plain", "{url}");
    }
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
        "aliases:\n    say: issue comment --repo example/project\n    twice: say\n    \"issue say\": 'issue comment -R $1 7'\n    script: '!gh pr merge 7 -R example/project'\n    long: |-\n        issue comment\n    harmless: issue comment -R example/other\n    ask: api graphql -f query=mutation{a}\n",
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
        &["api", PATH, "--brand-new"],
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
}

//! Writes that name a bot's repository by a former name.

use super::super::former_names::{self, tests::GitHub};
use super::super::live_owners::OwnerList;
use super::super::speech_policy_tests::Env;
use super::tests::*;
use super::*;

const FORMER: &str = "example/former";
const NOT_FOUND: &str = "gh: Not Found (HTTP 404)";

/// How a command goes on: with these arguments and this `GH_REPO`.
fn renamed(computer: &Automatic, args: &[&str], cwd: &Path) -> (Vec<String>, Option<String>) {
    let Some(Route::Renamed(_, command)) = route(&os(args), &computer.fixture.paths, cwd) else {
        panic!("{args:?}: {}", computer.route(&os(args), cwd));
    };
    let words = command.args.iter();
    let words = words.map(|word| word.to_str().unwrap().to_string());
    (words.collect(), std::env::var("GH_REPO").ok())
}

fn checkout(repository: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("git@github.com:{repository}.git");
    for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
        let mut git = std::process::Command::new("git");
        assert!(git
            .current_dir(dir.path())
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    dir
}

#[test]
fn a_write_under_a_former_name_goes_on_with_todays_name() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    // The second one was transferred.
    let _github = GitHub::answers(&[(FORMER, Ok(REPO)), ("person/moved", Ok("Example/Project"))]);
    let nowhere = tempfile::tempdir().unwrap();
    let bots = checkout(REPO);
    for (given, expected) in [
        (
            &[
                "issue",
                "comment",
                "7",
                "-R",
                "Example/Former",
                "-b",
                FORMER,
            ][..],
            &["issue", "comment", "7", "-R", REPO, "-b", FORMER][..],
        ),
        (
            &["issue", "comment", "7", "--repo=person/moved", "-b", "x"],
            &["issue", "comment", "7", "--repo=example/project", "-b", "x"],
        ),
        (
            &["issue", "close", "7", "-Rexample/former"],
            &["issue", "close", "7", "-Rexample/project"],
        ),
        (
            &[
                "issue",
                "comment",
                "https://github.com/example/former/issues/7#issue-1",
                "-b",
                "see https://github.com/example/former/issues/7",
            ],
            &[
                "issue",
                "comment",
                "https://github.com/example/project/issues/7#issue-1",
                "-b",
                "see https://github.com/example/former/issues/7",
            ],
        ),
        (
            &["repo", "delete", FORMER, "--yes"],
            &["repo", "delete", REPO, "--yes"],
        ),
        (
            &[
                "api",
                "-H",
                "a: b",
                "/repos/example/former/issues/7/comments?x=example/former",
                "-f",
                "body=example/former",
            ],
            &[
                "api",
                "-H",
                "a: b",
                "/repos/example/project/issues/7/comments?x=example/former",
                "-f",
                "body=example/former",
            ],
        ),
        (
            &[
                "api",
                "https://api.github.com/repos/person/moved",
                "-X",
                "PATCH",
            ],
            &[
                "api",
                "https://api.github.com/repos/example/project",
                "-X",
                "PATCH",
            ],
        ),
        (
            &[
                "api",
                "orgs/example/teams/t/repos/example/former",
                "-X",
                "PUT",
            ],
            &[
                "api",
                "orgs/example/teams/t/repos/example/project",
                "-X",
                "PUT",
            ],
        ),
    ] {
        for cwd in [nowhere.path(), bots.path()] {
            let (args, variable) = renamed(&computer, given, cwd);
            assert_eq!(args, expected, "in {}", cwd.display());
            assert_eq!(variable, None, "{given:?}");
        }
    }
    // The filter doesn't know whether `-m` takes the link for its value.
    let merge = |name: &str| format!("https://github.com/{name}/pull/7");
    let (former, today) = (merge(FORMER), merge(REPO));
    assert_eq!(
        renamed(&computer, &["pr", "merge", "-m", &former], nowhere.path()).0,
        ["pr", "merge", "-m", &today]
    );
    // The endpoint is written in a way that can't be replaced in place.
    let args = os(&["api", "repos/x/../example/former/issues", "-f", "title=x"]);
    let Some(Route::Refused(text)) = route(&args, &computer.fixture.paths, nowhere.path()) else {
        panic!("it goes to the bot's repository");
    };
    assert!(text.ends_with("GH_REPO=example/project."), "{text}");
}

#[test]
fn an_unread_service_connections_keeps_its_own_refusal() {
    let _lock = crate::test_env::process_env_lock();
    let _computer = Automatic::new();
    let text = refused(&comment_on(REPO));
    assert_eq!(text, unread_text(REPO));
    assert!(!text.contains("GitHub didn't answer"));
}

#[test]
fn a_former_name_outside_the_arguments_becomes_gh_repo() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let _github = GitHub::answers(&[(FORMER, Ok(REPO))]);
    let write = ["issue", "comment", "7", "-b", "x"];
    let former = checkout(FORMER);
    let expected = (write.map(String::from).to_vec(), Some(REPO.to_string()));
    {
        let args = os(&write);
        let route = route(&args, &computer.fixture.paths, former.path());
        assert!(matches!(route, Some(Route::Renamed(..))));
        // Only the repository in the variable is the shim's and `gh`'s target.
        let target = TargetRepository::from_invocation(&args);
        assert_eq!(target.repository_key(former.path()).as_deref(), Some(REPO));
    }
    assert_eq!(std::env::var_os("GH_REPO"), None, "only for this command");
    let _repo = Env::set("GH_REPO", Some(OsStr::new("github.com/Example/Former")));
    let nowhere = tempfile::tempdir().unwrap();
    let args = os(&write);
    let entered = route(&args, &computer.fixture.paths, nowhere.path());
    let Some(Route::Renamed(_, command)) = &entered else {
        panic!("GH_REPO names the bot's repository");
    };
    assert_eq!(command.args, args);
    assert_eq!(std::env::var("GH_REPO").ok(), expected.1);
}

#[test]
fn a_graphql_write_carries_todays_name() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let _github = GitHub::answers(&[(FORMER, Ok(REPO)), ("person/moved", Ok(REPO))]);
    let nowhere = tempfile::tempdir().unwrap();
    let document = |name: &str| {
        format!("query=mutation {{ createCommitOnBranch(input: {{branch: {{repositoryNameWithOwner: \"{name}\", branchName: \"main\"}}, message: {{headline: \"example/former\"}}}}) {{ clientMutationId }} }}")
    };
    let pair = |owner: &str, name: &str| {
        format!("--raw-field=query=mutation {{ a(owner: \"{owner}\", name: \"{name}\", body: \"former\") {{ b }} }}")
    };
    let given = [
        vec![
            "api".into(),
            "graphql".into(),
            "-f".into(),
            document("Example/Former"),
        ],
        vec!["api".into(), "graphql".into(), pair("person", "moved")],
        [
            "api",
            "graphql",
            "-f",
            "query=mutation($owner:String!,$name:String!){a(owner:$owner,name:$name){b}}",
            "-Fowner=example",
            "-f",
            "name=former",
            "-f",
            "body=former",
        ]
        .map(String::from)
        .to_vec(),
        [
            "api",
            "graphql",
            "-f",
            "query=mutation($i:I!){a(input:$i){b}}",
            "-f",
            "i[branch][repositoryNameWithOwner]=example/former",
        ]
        .map(String::from)
        .to_vec(),
    ];
    let expected = [
        vec!["api".into(), "graphql".into(), "-f".into(), document(REPO)],
        vec!["api".into(), "graphql".into(), pair("example", "project")],
        [
            "api",
            "graphql",
            "-f",
            "query=mutation($owner:String!,$name:String!){a(owner:$owner,name:$name){b}}",
            "-Fowner=example",
            "-f",
            "name=project",
            "-f",
            "body=former",
        ]
        .map(String::from)
        .to_vec(),
        [
            "api",
            "graphql",
            "-f",
            "query=mutation($i:I!){a(input:$i){b}}",
            "-f",
            "i[branch][repositoryNameWithOwner]=example/project",
        ]
        .map(String::from)
        .to_vec(),
    ];
    for repository in [None, Some(OsStr::new(OTHER_REPO))] {
        // The text counts, wherever `GH_REPO` leads.
        let _repo = Env::set("GH_REPO", repository);
        for (given, expected) in given.iter().zip(&expected) {
            let args: Vec<&str> = given.iter().map(String::as_str).collect();
            assert_eq!(&renamed(&computer, &args, nowhere.path()).0, expected);
        }
    }
    // By node id, only `GH_REPO` says where it goes.
    let resolve = "query=mutation{resolveReviewThread(input:{threadId:\"PRRT_1\"}){thread{id}}}";
    let args = ["api", "graphql", "-f", resolve];
    let _repo = Env::set("GH_REPO", Some(OsStr::new(FORMER)));
    let route = route(&os(&args), &computer.fixture.paths, nowhere.path());
    assert!(matches!(route, Some(Route::Renamed(..))));
    assert_eq!(std::env::var("GH_REPO").unwrap(), REPO);
}

fn former_name_unread_text(repository: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: GitHub didn't answer whether {repository} has another name today, so AFT can't tell which bot belongs to it and `issue comment` is refused. Try again in a moment.")
}

#[test]
fn without_an_answer_the_bot_is_unknown_and_without_a_repository_nothing_changes() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    for error in [
        "error connecting to api.github.com",
        "gh: API rate limit exceeded (HTTP 403)",
        "gh: Bad credentials (HTTP 401)",
        "15 s rename check deadline exceeded",
        "To get started with GitHub CLI, please run:  gh auth login",
    ] {
        let _github = GitHub::answers(&[(FORMER, Err(error))]);
        assert_eq!(
            refused(&comment_on(FORMER)),
            former_name_unread_text(FORMER),
            "{error}"
        );
    }
    for answer in ["", "null", "a/b/c"] {
        let _github = GitHub::answers(&[(FORMER, Ok(answer))]);
        assert_eq!(
            refused(&comment_on(FORMER)),
            former_name_unread_text(FORMER),
            "{answer}"
        );
    }
    // A Service Connections that doesn't answer keeps its own refusal.
    let _github = GitHub::answers(&[(FORMER, Err(NOT_FOUND))]);
    assert_eq!(run_command(&comment_on(FORMER)), untouched());
    // The name of today has no bot either, or AFT may not use it.
    let _github = GitHub::answers(&[(FORMER, Ok("example/second"))]);
    assert_eq!(run_command(&comment_on(FORMER)), untouched());
    let unusable = json!({"result":{"generation":2,"bindings":[],"unusable":[
        {"repository":"example/second","agent_id":"agent-one","reason":"new"}]}});
    computer.answers(OwnerList::from_reply(&unusable).unwrap());
    assert!(refused(&comment_on(FORMER)).contains("bot can't be used right now"));
}

#[test]
fn github_is_asked_only_about_a_write_without_a_bot() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let github = GitHub::answers(&[(FORMER, Ok(REPO))]);
    let nowhere = tempfile::tempdir().unwrap();
    let route = |args: &[OsString]| computer.route(args, nowhere.path());
    computer.answers(list(1, &[]));
    assert_eq!(route(&comment_on(FORMER)), "plain", "no bot at all");
    computer.answers(list(2, &[REPO]));
    assert_eq!(route(&comment_on(REPO)), "governed");
    for args in [
        &["issue", "list", "-R", FORMER][..],
        &["api", "repos/example/former/issues"],
        &["repo", "clone", FORMER],
        &["gist", "create", "x"],
        &["api", "user/repos", "-f", "name=x"],
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "ghe.example.com/example/former",
        ],
        &[
            "api",
            "--hostname",
            "ghe.example.com",
            "repos/example/former",
            "-X",
            "PATCH",
        ],
    ] {
        assert_eq!(route(&os(args)), "plain", "{args:?}");
    }
    {
        let _host = Env::set("GH_HOST", Some(OsStr::new("ghe.example.com")));
        assert_eq!(route(&comment_on(FORMER)), "plain");
    }
    {
        let _worker = Env::set(
            crate::gh_shim_paths::GH_SHIM_WORKER_ENV,
            Some(OsStr::new("1")),
        );
        assert_eq!(route(&comment_on(FORMER)), "governed");
    }
    assert_eq!(github.asked(), [""; 0]);
    assert!(!former_names::leads_to_a_bot(FORMER));
    assert_eq!(route(&comment_on(FORMER)), "renamed");
    assert!(former_names::leads_to_a_bot(FORMER), "the daemon finds it");
    assert_eq!(route(&comment_on(FORMER)), "renamed");
    assert_eq!(github.asked(), [FORMER]);
}

/// Behind an alias, the governed path refuses the write as for today's name.
#[test]
fn an_alias_with_a_former_name_does_not_run() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let _github = GitHub::answers(&[(FORMER, Ok(REPO))]);
    let config = tempfile::tempdir().unwrap();
    fs::write(
        config.path().join("config.yml"),
        "aliases:\n    say: issue comment --repo example/former -b x\n",
    )
    .unwrap();
    let _config = Env::set("GH_CONFIG_DIR", Some(config.path().as_os_str()));
    refused(&os(&["say", "7"]));
}

#[test]
fn a_setting_finds_the_bot_of_a_former_name_too() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let _on = Env::set(
        crate::gh_shim_paths::GH_SHIM_ENABLED_ENV,
        Some(OsStr::new("1")),
    );
    let not_bound = "example/former, which is not a bot-bound repository";
    let enter = || {
        let args = comment_on(FORMER);
        let entered = enter(&args, &computer.fixture.paths, &mut |_, _, _| 0);
        entered.map(|entered| entered.args(&args).to_vec())
    };
    {
        let _github = GitHub::answers(&[(FORMER, Err(NOT_FOUND))]);
        assert!(refused(&comment_on(FORMER)).contains(not_bound));
        assert_eq!(enter(), Ok(comment_on(FORMER)));
    }
    {
        let _github = GitHub::answers(&[(FORMER, Err("offline"))]);
        assert_eq!(
            refused(&comment_on(FORMER)),
            former_name_unread_text(FORMER)
        );
    }
    let _github = GitHub::answers(&[(FORMER, Ok(REPO))]);
    assert_eq!(enter(), Ok(comment_on(REPO)));
    // Only the daemon is missing.
    assert!(!refused(&comment_on(FORMER)).contains("not a bot-bound"));
}

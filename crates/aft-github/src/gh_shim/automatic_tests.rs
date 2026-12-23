use std::sync::Arc;

use super::super::live_owners::{for_root, forget_for_test, OwnerList, OwnerView, FILE_NAME};
use super::super::speech_policy_tests::{Env, RunWithFixture};
use super::super::*;
use super::*;

const REPO: &str = "example/project";
const OTHER_REPO: &str = "example/other";
const BOT: &str = "agent-one";
const KNOWN_FILE: &str = "gh-known-bots.json";

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn comment_on(repository: &str) -> Vec<OsString> {
    os(&["issue", "comment", "7", "--repo", repository, "--body", "x"])
}

fn list(generation: u64, repositories: &[&str]) -> OwnerList {
    let rows: Vec<_> = repositories
        .iter()
        .map(|repository| json!({"repository":repository,"agent_id":BOT,"app_handle_id":"app"}))
        .collect();
    OwnerList::from_reply(&json!({"result":{"generation":generation,"bindings":rows}})).unwrap()
}

/// A computer without a signed list and with an empty configuration, in a shell
/// that got the shim because a bot is connected.
struct Automatic {
    fixture: RunWithFixture,
    _env: [Env; 3],
}

impl Automatic {
    fn new() -> Self {
        let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
        let root = &fixture.paths.root;
        fs::remove_dir_all(root).unwrap();
        fs::create_dir_all(root).unwrap();
        forget_for_test(root);
        fs::write(
            crate::subc_config::cortexkit_user_config_path().unwrap(),
            "{}",
        )
        .unwrap();
        let env = [
            Env::set(enable_gate::TEST_HONOUR_MARKER_ENV, Some(OsStr::new("1"))),
            Env::set(AUTOMATIC_ENV, Some(OsStr::new("1"))),
            Env::set(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV, None),
        ];
        Self { fixture, _env: env }
    }

    fn root(&self) -> &Path {
        &self.fixture.paths.root
    }

    /// Service Connections answers with this list.
    fn answers(&self, list: OwnerList) {
        let owners = for_root(self.root());
        owners.described(owners.describe_started(), true);
        owners.list_read(owners.read_started(), Ok(list));
    }

    /// AFT starts again and has only its files.
    fn restart(&self) {
        forget_for_test(self.root());
        for_root(self.root()).restore_file();
    }

    fn route(&self, args: &[OsString], cwd: &Path) -> &'static str {
        match route(args, &self.fixture.paths, cwd) {
            None => "setting",
            Some(Route::Plain) => "plain",
            Some(Route::Refused(_)) => "refused",
            Some(Route::Governed(_)) if owner_unread() => "unread",
            Some(Route::Governed(_)) => "governed",
        }
    }
}

/// Run a command as the shim does: its exit code, whether it reached the real
/// `gh`, and what the shim itself wrote.
fn run_command(args: &[OsString]) -> (i32, bool, Vec<String>) {
    let (_capture, lines) = capture_refusals_for_test();
    let native = Cell::new(false);
    let status = run_with(
        args,
        |_| {
            native.set(true);
            0
        },
        |_, _, _, _| Ok(None),
    );
    let lines = lines.lock().unwrap().clone();
    (status, native.get(), lines)
}

fn untouched() -> (i32, bool, Vec<String>) {
    (0, true, Vec::new())
}

fn refused(args: &[OsString]) -> String {
    let (status, native, lines) = run_command(args);
    assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false), "{args:?}");
    lines.concat()
}

fn unread_text(repository: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: AFT could not read from Service Connections which bot belongs to {repository}, so `issue comment` is refused, also with GH_SHIM_BYPASS=operator. Start the command again, and tell the operator if it repeats.")
}

#[test]
fn without_a_setting_only_a_repository_with_a_bot_is_governed() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    assert_eq!(run_command(&comment_on(REPO)), untouched(), "nothing known");
    computer.answers(list(0, &[]));
    assert_eq!(run_command(&comment_on(REPO)), untouched(), "no bot at all");

    computer.answers(list(1, &[REPO]));
    let text = refused(&comment_on(REPO));
    assert!(
        text.contains("gh_shim_"),
        "only the daemon is missing: {text}"
    );
    let merge = |repository: &str| os(&["pr", "merge", "7", "--squash", "--repo", repository]);
    assert!(refused(&merge(REPO)).contains("GH_SHIM_BYPASS=operator"));
    for command in [
        comment_on(OTHER_REPO),
        merge(OTHER_REPO),
        os(&[
            "api",
            "repos/example/other/issues/7/comments",
            "-f",
            "body=x",
        ]),
        os(&["release", "delete", "v1", "--yes", "--repo", OTHER_REPO]),
        os(&["some-extension", "--repo", OTHER_REPO]),
        os(&["issue", "list", "--repo", OTHER_REPO]),
        os(&["issue", "list", "--repo", REPO]),
    ] {
        assert_eq!(run_command(&command), untouched(), "{command:?}");
    }
}

#[test]
fn an_explicit_setting_wins_in_both_directions() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    {
        // `true`: also where no bot is, and a shell can't weaken it.
        let _on = Env::set(
            crate::gh_shim_paths::GH_SHIM_ENABLED_ENV,
            Some(OsStr::new("1")),
        );
        assert!(refused(&comment_on(OTHER_REPO)).contains("which is not a bot-bound repository"));
    }
    let config = |shim, shim_automatic| GithubConfig {
        shim,
        shim_automatic,
        ..GithubConfig::default()
    };
    assert!(interposed(&config(true, false)));
    assert!(!interposed(&config(false, false)), "`false`");
    assert!(interposed(&config(false, true)));
    assert!(serves_workers(&config(false, true)));
    computer.answers(list(2, &[]));
    assert!(!interposed(&config(false, true)), "no bot is connected");
    assert!(interposed(&config(true, false)));
}

/// Neither a restart, nor an error, nor a Service Connections that no longer
/// offers its list says that a bot is gone.
#[test]
fn silence_never_turns_a_known_bot_back_into_the_persons_login() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[REPO]));
    let owners = || for_root(computer.root());
    let governed = |when: &str| {
        assert_eq!(
            computer.route(&comment_on(REPO), Path::new("/")),
            "governed",
            "{when}"
        );
        assert_eq!(run_command(&comment_on(OTHER_REPO)), untouched(), "{when}");
    };
    owners().list_read(owners().read_started(), Err("no answer".into()));
    owners().describe_failed(owners().describe_started());
    governed("no answer");
    computer.restart();
    governed("a restart of AFT");

    owners().described(owners().describe_started(), false);
    for restarted in [false, true] {
        if restarted {
            computer.restart();
        }
        assert!(!computer.root().join(FILE_NAME).exists());
        for bypass in [None, Some(OsStr::new("operator"))] {
            let _bypass = Env::set("GH_SHIM_BYPASS", bypass);
            assert_eq!(refused(&comment_on(REPO)), unread_text(REPO));
        }
        assert_eq!(
            run_command(&os(&["issue", "list", "--repo", REPO])),
            untouched()
        );
        assert_eq!(run_command(&comment_on(OTHER_REPO)), untouched());
    }
    computer.answers(list(3, &[REPO]));
    governed("the list is back");
    assert!(!computer.root().join(KNOWN_FILE).exists());
}

#[test]
fn a_damaged_record_is_no_proof_that_there_was_no_bot() {
    let _lock = crate::test_env::process_env_lock();
    for damage in [
        "",
        "{\"format_version\":1,\"gener",
        r#"{"format_version":9}"#,
    ] {
        let computer = Automatic::new();
        fs::write(computer.root().join(FILE_NAME), damage).unwrap();
        for restarted in [false, true] {
            if restarted {
                computer.restart();
            }
            assert_eq!(refused(&comment_on(REPO)), unread_text(REPO));
            assert_eq!(
                run_command(&os(&["issue", "list", "--repo", REPO])),
                untouched()
            );
        }
        computer.answers(list(1, &[OTHER_REPO]));
        assert_eq!(run_command(&comment_on(REPO)), untouched());
    }
    // Service Connections decides, but AFT never got a list from it.
    let computer = Automatic::new();
    let owners = for_root(computer.root());
    owners.described(owners.describe_started(), true);
    computer.restart();
    assert_eq!(owners.view(), OwnerView::Live(None));
    assert_eq!(run_command(&comment_on(REPO)), untouched());
}

#[test]
fn only_a_newer_list_or_a_confirmed_older_one_disconnects_a_bot() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(5, &[REPO]));
    // Taking a permission away doesn't move the generation.
    computer.answers(list(5, &[]));
    assert_eq!(run_command(&comment_on(REPO)), untouched());

    computer.answers(list(6, &[REPO]));
    // Just started, Service Connections is still behind.
    computer.answers(list(5, &[OTHER_REPO]));
    assert_eq!(computer.route(&comment_on(REPO), Path::new("/")), "unread");
    assert_eq!(
        computer.route(&comment_on(OTHER_REPO), Path::new("/")),
        "governed"
    );
    computer.restart();
    assert_eq!(computer.route(&comment_on(REPO), Path::new("/")), "unread");
    computer.answers(list(7, &[OTHER_REPO]));
    assert_eq!(run_command(&comment_on(REPO)), untouched());
}

#[test]
fn a_checkout_follows_the_repository_that_gh_takes() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let checkout = |remotes: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        for (name, repository) in remotes {
            let url = format!("git@github.com:{repository}.git");
            git(dir.path(), &["remote", "add", name, &url]);
        }
        dir
    };
    let write = os(&["issue", "comment", "7", "--body", "x"]);
    let read = os(&["issue", "list"]);
    let on = |dir: &tempfile::TempDir, args: &[OsString]| computer.route(args, dir.path());

    let own = checkout(&[("origin", REPO)]);
    assert_eq!(on(&own, &write), "governed");
    assert_eq!(
        on(&own, &comment_on(OTHER_REPO)),
        "plain",
        "names another one"
    );
    assert_eq!(
        on(&own, &os(&["repo", "create", "example/new"])),
        "governed"
    );
    let other = checkout(&[("origin", OTHER_REPO)]);
    assert_eq!(on(&other, &write), "plain");
    assert_eq!(on(&other, &comment_on(REPO)), "governed", "names the bot's");
    assert_eq!(
        on(&tempfile::tempdir().unwrap(), &write),
        "plain",
        "no checkout"
    );

    // In a fork's checkout `gh` writes to the original repository.
    let fork = checkout(&[("origin", OTHER_REPO), ("upstream", REPO)]);
    assert_eq!(on(&fork, &write), "refused");
    assert_eq!(on(&fork, &read), "plain");
    let Some(Route::Refused(text)) = route(&write, &computer.fixture.paths, fork.path()) else {
        panic!("the write would go to the bot's repository");
    };
    assert_eq!(text, "`issue comment` would act on example/project, which has a bot, but this checkout's `origin` is another repository. Nothing was sent. Run the command again with GH_REPO=example/project.");
    {
        let _repo = Env::set("GH_REPO", Some(OsStr::new(REPO)));
        assert_eq!(on(&fork, &write), "governed", "the advice works");
    }
    git(
        fork.path(),
        &["config", "remote.origin.gh-resolved", "base"],
    );
    assert_eq!(
        on(&fork, &write),
        "plain",
        "gh repo set-default chose the fork"
    );
    git(other.path(), &["config", "remote.origin.gh-resolved", REPO]);
    assert_eq!(on(&other, &write), "refused", "chosen, but no remote");
}

fn git(cwd: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "{args:?}");
}

/// A worker without a jail runs the real `gh` today when nobody set the shim.
/// That stays, except where a bot is connected.
#[test]
fn a_marked_worker_changes_only_where_a_bot_is_connected() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(1, &[REPO]));
    let _worker = Env::set(
        crate::gh_shim_paths::GH_SHIM_WORKER_ENV,
        Some(OsStr::new("1")),
    );
    assert_eq!(run_command(&comment_on(OTHER_REPO)), untouched());
    assert!(refused(&comment_on(REPO)).contains("gh_shim_worker_write_refused"));
}

#[test]
fn the_daemons_connection_counts_only_where_the_configuration_names_none() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let connection = computer.root().join("connection.json");
    fs::write(&connection, "{}").unwrap();
    let _connection = Env::set(CONNECTION_FILE_ENV, Some(connection.as_os_str()));
    assert_eq!(configured_connection_file(), Some(connection.clone()));
    let own = computer.root().join("own.json");
    fs::write(&own, "{}").unwrap();
    let config = json!({"subc":{"connection_file":own}}).to_string();
    assert_eq!(connection_file_for_route(Some(&config)), Some(own));
    let _by_setting = Env::set(AUTOMATIC_ENV, None);
    assert_eq!(configured_connection_file(), None);
}

#[test]
fn an_older_list_counts_after_a_minute() {
    use std::time::Instant;
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(6, &[REPO]));
    let owners = for_root(computer.root());
    let now = Instant::now();
    let older = || Arc::new(list(2, &[]));
    owners.learn_at(&older(), now);
    owners.learn_at(&older(), now + Duration::from_secs(59));
    assert!(owners.knows_a_bot());
    owners.learn_at(&older(), now + Duration::from_secs(60));
    assert!(!owners.knows_a_bot(), "Service Connections was set up anew");
}

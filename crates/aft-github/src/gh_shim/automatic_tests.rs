use std::sync::Arc;

use super::super::live_owners::{for_root, forget_for_test, OwnerList, FILE_NAME};
use super::super::speech_policy_tests::{Env, RunWithFixture};
use super::*;

pub(super) const REPO: &str = "example/project";
pub(super) const OTHER_REPO: &str = "example/other";
const BOT: &str = "agent-one";
const KNOWN_FILE: &str = "gh-known-bots.json";

pub(super) fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

pub(super) fn comment_on(repository: &str) -> Vec<OsString> {
    os(&["issue", "comment", "7", "--repo", repository, "--body", "x"])
}

pub(super) fn list(generation: u64, repositories: &[&str]) -> OwnerList {
    let rows: Vec<_> = repositories
        .iter()
        .map(|repository| json!({"repository":repository,"agent_id":BOT,"app_handle_id":"app"}))
        .collect();
    OwnerList::from_reply(&json!({"result":{"generation":generation,"bindings":rows}})).unwrap()
}

/// A computer without a signed list and with an empty configuration, in a shell
/// that got the shim because a bot is connected.
pub(super) struct Automatic {
    pub(super) fixture: RunWithFixture,
    _env: [Env; 3],
}

impl Automatic {
    pub(super) fn new() -> Self {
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

    pub(super) fn root(&self) -> &Path {
        &self.fixture.paths.root
    }

    /// Service Connections answers with this list.
    pub(super) fn answers(&self, list: OwnerList) {
        let owners = for_root(self.root());
        owners.described(owners.describe_started(), true);
        owners.list_read(owners.read_started(), Ok(list));
    }

    /// AFT starts again and has only its files.
    pub(super) fn restart(&self) {
        forget_for_test(self.root());
        for_root(self.root()).restore_file();
    }

    pub(super) fn route(&self, args: &[OsString], cwd: &Path) -> &'static str {
        match route(args, &self.fixture.paths, cwd) {
            None => "setting",
            Some(Route::Plain) => "plain",
            Some(Route::Refused(_)) => "refused",
            Some(Route::Renamed(..)) => "renamed",
            Some(Route::Governed(_)) if owner_unread() => "unread",
            Some(Route::Governed(_)) => "governed",
        }
    }
}

/// Run a command as the shim does: its exit code, whether it reached the real
/// `gh`, and what the shim itself wrote.
pub(super) fn run_command(args: &[OsString]) -> (i32, bool, Vec<String>) {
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

pub(super) fn untouched() -> (i32, bool, Vec<String>) {
    (0, true, Vec::new())
}

pub(super) fn refused(args: &[OsString]) -> String {
    let (status, native, lines) = run_command(args);
    assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false), "{args:?}");
    lines.concat()
}

pub(super) fn unread_text(repository: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: AFT could not read from Service Connections which bot belongs to {repository}, so `issue comment` is refused, also with GH_SHIM_BYPASS=operator. Start the command again, and tell the operator if it repeats.")
}

#[test]
fn without_a_setting_only_a_repository_with_a_bot_is_governed() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    // AFT marks a shell only when it knows a bot, so a missing record means that
    // this shell doesn't find it.
    assert_eq!(refused(&comment_on(REPO)), unread_text(REPO));
    computer.answers(list(0, &[]));
    assert_eq!(run_command(&comment_on(REPO)), untouched(), "no bot at all");

    computer.answers(list(1, &[REPO]));
    let text = refused(&comment_on(REPO));
    assert!(
        text.contains("gh_shim_"),
        "only the daemon is missing: {text}"
    );
    let merge = |repository: &str| os(&["pr", "merge", "7", "--squash", "--repo", repository]);
    refused(&merge(REPO));
    for command in [
        comment_on(OTHER_REPO),
        merge(OTHER_REPO),
        os(&["release", "delete", "v1", "--yes", "--repo", OTHER_REPO]),
        os(&["issue", "list", "--repo", OTHER_REPO]),
        os(&["issue", "list", "--repo", REPO]),
    ] {
        assert_eq!(run_command(&command), untouched(), "{command:?}");
    }
    // Neither an endpoint nor the flag of an extension takes a command out of a
    // checkout, so these run in a directory that isn't part of one.
    let nowhere = tempfile::tempdir().unwrap();
    let endpoint = "repos/example/other/issues/7/comments";
    for command in [
        &["api", endpoint, "-f", "body=x"][..],
        &["some-extension", "--repo", OTHER_REPO],
    ] {
        assert_eq!(computer.route(&os(command), nowhere.path()), "plain");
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
    // Service Connections decides, but AFT never got a list from it. New shells
    // get the shim then, because any repository may have a bot.
    let computer = Automatic::new();
    let owners = for_root(computer.root());
    owners.described(owners.describe_started(), true);
    for restarted in [false, true] {
        if restarted {
            computer.restart();
        }
        assert!(for_root(computer.root()).knows_a_bot());
        assert_eq!(refused(&comment_on(REPO)), unread_text(REPO));
    }
    computer.answers(list(0, &[]));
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

/// A worker writes and reads only as the bot, also where none is connected.
#[test]
fn a_marked_worker_never_reaches_the_persons_gh() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let _worker = Env::set(
        crate::gh_shim_paths::GH_SHIM_WORKER_ENV,
        Some(OsStr::new("1")),
    );
    for bots in [&[REPO][..], &[]] {
        computer.answers(list(1, bots));
        for repository in [REPO, OTHER_REPO] {
            for command in [
                comment_on(repository),
                os(&["issue", "list", "--repo", repository]),
            ] {
                let status = run_with_native(
                    &command,
                    |guard, args, relay| {
                        assert!(guard.is_some(), "the short way: {args:?}");
                        // What the real start of `gh` would check.
                        native_guard::dispatch_with(
                            args,
                            &relay.relay,
                            native_guard::ShellSignals::from_process(),
                            |_| Ok(None),
                            |_| panic!("the person's gh ran: {args:?}"),
                        )
                    },
                    &mut |_, _, _, _| Ok(None),
                );
                assert_eq!(status, REFUSAL_EXIT_STATUS, "{command:?}");
            }
        }
    }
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
    let at = |seconds| now + Duration::from_secs(seconds);
    let older = |generation| Arc::new(list(generation, &[]));
    // The first older list came ten minutes ago, but the minute starts again
    // with a different one.
    owners.answered_at(&older(5), at(0));
    owners.answered_at(&older(2), at(600));
    owners.answered_at(&older(2), at(659));
    assert!(owners.knows_a_bot());
    owners.answered_at(&older(2), at(660));
    assert!(!owners.knows_a_bot(), "Service Connections was set up anew");
}

#[test]
fn review_thread_operator_bypass_in_automatic_mode_works_like_the_signed_list() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let _clean = [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GH_CONFIG_DIR",
        "AFT_GH_SHIM_WORKER",
        "AFT_GH_READ_SOCKET",
        "AFT_GH_READ_CAPABILITY_FILE",
    ]
    .map(|key| Env::set(key, None));
    computer.answers(list(1, &[REPO]));
    let paths = &computer.fixture.paths;
    assert!(
        !paths.manifest.exists(),
        "automatic mode here has no signed list"
    );

    let connection = computer.root().join("connection.json");
    fs::write(&connection, "{}").unwrap();
    let config = crate::subc_config::cortexkit_user_config_path().unwrap();
    fs::write(
        &config,
        json!({"subc": {"connection_file": connection}}).to_string(),
    )
    .unwrap();

    let resolve_query = r#"mutation { resolveReviewThread(input: {threadId: "PRRT_auto1"}) { thread { isResolved } } }"#;
    let unresolve_query = r#"mutation($id: ID!) { unresolveReviewThread(input: {threadId: $id}) { thread { isResolved } } }"#;
    let args = os(&[
        "api",
        "graphql",
        "-f",
        &format!("query={resolve_query}"),
        "--repo",
        REPO,
    ]);

    // Aimed at a repository with a bot, automatic mode governs it with or without
    // the bypass; with nothing naming a bot repository, bypass alone lets it go on
    // to the governed path, where the bypass leaves an audit line.
    assert_eq!(computer.route(&args, Path::new("/")), "governed");
    let bare = os(&["api", "graphql", "-f", &format!("query={resolve_query}")]);
    assert_eq!(computer.route(&bare, Path::new("/")), "refused");
    {
        let _bypass = Env::set("GH_SHIM_BYPASS", Some(OsStr::new("operator")));
        assert_eq!(computer.route(&bare, Path::new("/")), "governed");
    }

    // Record a working bot route so run_with reaches rung-3 dispatch without a daemon.
    let target = TargetRepository::from_invocation(&args);
    let cwd = std::env::current_dir().unwrap();
    let provenance = RungRecordProvenance::for_target(&target, &cwd);
    let owners = super::super::live_owners::view(paths);
    let record = RungDetermination::r3(unix_seconds(), 1, &provenance)
        .under(&owners)
        .record;
    write_rung_record_silently(paths, &record);

    let _bypass = Env::set("GH_SHIM_BYPASS", Some(OsStr::new("operator")));
    let mut native_calls = 0;
    let status = run_with(
        &args,
        |forwarded| {
            native_calls += 1;
            assert_eq!(
                forwarded,
                os(&["api", "graphql", "-f", &format!("query={resolve_query}")]).as_slice()
            );
            77
        },
        |_, _, _, _| Ok(None),
    );
    assert_eq!(status, 77);
    assert_eq!(native_calls, 1);

    let unresolve_args = os(&[
        "api",
        "graphql",
        "-f",
        &format!("query={unresolve_query}"),
        "-f",
        "id=PRRT_auto1",
        "--repo",
        REPO,
    ]);
    let unresolve_status = run_with(&unresolve_args, |_| 78, |_, _, _, _| Ok(None));
    assert_eq!(unresolve_status, 78);

    let (audit, error) = read_bypass_audit(paths);
    assert!(error.is_none(), "{error:?}");
    let audit = audit.unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0]["tuple"], "graphql resolvereviewthread");
    assert_eq!(audit[0]["repository"], REPO);
    assert_eq!(audit[1]["tuple"], "graphql unresolvereviewthread");
    assert_eq!(audit[1]["repository"], REPO);
    assert!(!paths.manifest.exists());

    // Without the bypass the same command never reaches the operator's gh.
    {
        let _no_bypass = Env::set("GH_SHIM_BYPASS", None);
        let (_sink, lines) = capture_refusals_for_test();
        let status = run_with(
            &args,
            |_| panic!("no-bypass call reached operator gh"),
            |_, _, _, _| Ok(None),
        );
        assert_eq!(status, REFUSAL_EXIT_STATUS);
        assert!(!lines.lock().unwrap().is_empty());
    }

    // A lookalike document does not take the review-thread path: on the governed
    // dispatch it stays unclassified in the built-in list, and through the full
    // entry point it keeps today's unbound endpoint-write rule instead. Name the
    // repository with GH_REPO here so no flag confuses `gh api` guards.
    let lookalike = os(&[
        "api",
        "graphql",
        "-f",
        r#"query=mutation { resolveReviewThread(input: {threadId: "PRRT_auto1"}) { thread { isResolved } } addComment(input: {subjectId: "X", body: "y"}) { clientMutationId } }"#,
    ]);
    let builtin_manifest = command_list::in_force(&owners).expect("built-in list in force");
    assert!(builtin_manifest.is_built_in());
    {
        let _gh_repo = Env::set("GH_REPO", Some(OsStr::new(REPO)));
        {
            let (_sink, lines) = capture_refusals_for_test();
            let status = dispatch_r3(
                &lookalike,
                classify(&lookalike, &builtin_manifest, "linux"),
                &builtin_manifest,
                paths,
                &record,
                &AgentBinding {
                    repo: REPO.into(),
                    agent_id: BOT.into(),
                },
                unix_seconds(),
                |_| panic!("unclassified lookalike bypassed governed dispatch"),
            );
            assert_eq!(status, REFUSAL_EXIT_STATUS);
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].contains("is not in AFT's list of GitHub commands for bots"),
                "{lines:?}"
            );
            assert!(
                lines[0]
                    .contains("GH_SHIM_BYPASS does not apply to commands that are not in the list"),
                "{lines:?}"
            );
            assert!(names_no_signed_list(&lines[0]), "{lines:?}");
        }
        {
            let _no_bypass = Env::set("GH_SHIM_BYPASS", None);
            let (_sink, lines) = capture_refusals_for_test();
            let status = run_with(
                &lookalike,
                |_| panic!("lookalike without bypass reached operator gh"),
                |_, _, _, _| Ok(None),
            );
            assert_eq!(status, REFUSAL_EXIT_STATUS);
            assert!(
                lines.lock().unwrap()[0].starts_with("gh-shim: gh_shim_unbound_target: "),
                "{lines:?}"
            );
            assert_eq!(read_bypass_audit(paths).0.unwrap().len(), 2);
        }
        let status = run_with(&lookalike, |_| 79, |_, _, _, _| Ok(None));
        assert_eq!(
            status, 79,
            "today's unbound bypass still runs undeclared API writes"
        );
        let audit = read_bypass_audit(paths).0.unwrap();
        assert_eq!(audit.len(), 3);
        assert_eq!(audit[2]["tuple"], "api:POST:/graphql");
    }
}

fn names_no_signed_list(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    !lower.contains("manifest") && !lower.contains("signed")
}

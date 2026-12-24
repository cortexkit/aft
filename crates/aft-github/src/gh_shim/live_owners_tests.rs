#[cfg(unix)]
use super::super::speech_policy_tests::Env;
use super::super::speech_policy_tests::RunWithFixture;
use super::super::*;
use super::*;
#[cfg(unix)]
use crate::gh_shim_speech::start_view::PROVISIONED_ENV;
use std::cell::Cell;

const SIGNED_REPO: &str = "cortexkit/aft";
const LIVE_REPO: &str = "live/only";
const AGENT: &str = "alfonso-aft";

fn list(generation: u64, rows: &[(&str, &str)]) -> OwnerList {
    let bindings: Vec<_> = rows
        .iter()
        .map(|(repository, agent)| {
            json!({"repository":repository,"agent_id":agent,"app_handle_id":"app"})
        })
        .collect();
    OwnerList::from_reply(&json!({"result":{"generation":generation,"bindings":bindings}})).unwrap()
}

/// Write the file through the daemon's own path and drop its memory, so the
/// shell under test has only the file.
fn publish(paths: &StatePaths, outcome: Result<OwnerList, String>) {
    let owners = for_root(&paths.root);
    assert!(owners.described(owners.describe_started(), true));
    owners.list_read(owners.read_started(), outcome);
    forget_for_test(&paths.root);
}

fn comment_on(repository: &str) -> Vec<OsString> {
    [
        "issue", "comment", "7", "--repo", repository, "--body", "body",
    ]
    .into_iter()
    .map(Into::into)
    .collect()
}

/// Run a command the way the shim does and return its refusals. The real `gh`
/// would use the operator's login, so reaching it fails the test.
#[cfg(unix)]
fn refusals(args: &[OsString]) -> Vec<String> {
    let (_capture, lines) = capture_refusals_for_test();
    let status = run_with(
        args,
        |_| panic!("the command would have run under the operator's login"),
        |_, _, _, _| Ok(None),
    );
    assert_eq!(status, REFUSAL_EXIT_STATUS);
    let lines = lines.lock().unwrap().clone();
    lines
}

#[cfg(unix)]
fn unbound_text(why: &str, repository: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: `issue comment` targets {repository}, {why}; bot speech is not possible there, and upstream gh would run it under the operator's own login. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.")
}

#[cfg(unix)]
fn unread_text(command: &str, repository: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: AFT could not read from Service Connections which bot belongs to {repository}, so `{command}` is refused, also with GH_SHIM_BYPASS=operator. Start the command again, and tell the operator if it repeats.")
}

#[test]
fn the_live_owners_replace_only_the_resolved_list_never_a_stored_one() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let paths = &fixture.paths;
    let now = unix_seconds();
    let stored = || {
        [
            &paths.manifest,
            &paths.last_valid_manifest,
            &paths.version_high_water,
        ]
        .map(|path| fs::read(path).unwrap())
    };
    let resolved = |paths: &StatePaths| {
        let ManifestResolution::Active(manifest) = resolve_manifest(paths, now) else {
            panic!("a list is active");
        };
        (manifest.owner_source, manifest.bindings)
    };
    let before = stored();
    let signed = (
        OwnerSource::SignedList,
        BTreeMap::from([(SIGNED_REPO.to_string(), AGENT.to_string())]),
    );
    assert_eq!(resolved(paths), signed);

    publish(paths, Ok(list(6, &[(LIVE_REPO, AGENT)])));
    let live = (
        OwnerSource::ServiceConnections,
        BTreeMap::from([(LIVE_REPO.to_string(), AGENT.to_string())]),
    );
    assert_eq!(resolved(paths), live);
    assert_eq!(resolved(&paths.clone().for_daemon()), live);
    assert_eq!(stored(), before);
    // The daemon's copy of the signed policy keeps the signed owners.
    let (_, captured, _) = capture_speech_policy_at(paths).unwrap().unwrap();
    assert_eq!(captured, signed.1);

    // A damaged signed list means nothing here: the built-in list decides.
    fs::write(&paths.manifest, "damaged").unwrap();
    assert_eq!(resolved(paths), live);
    forget_for_test(&paths.root);
}

#[cfg(unix)]
#[test]
fn a_shell_follows_the_live_owner_and_not_the_signed_one() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let signed_reason =
        "which is not a bot-bound repository (the signed gh routing manifest binds no bot to it)";
    assert_eq!(
        refusals(&comment_on(LIVE_REPO)),
        [unbound_text(signed_reason, LIVE_REPO)]
    );

    publish(&fixture.paths, Ok(list(6, &[(LIVE_REPO, AGENT)])));
    let live_reason =
        "which is not a bot-bound repository (no bot is connected to it in Service Connections)";
    assert_eq!(
        refusals(&comment_on(SIGNED_REPO)),
        [unbound_text(live_reason, SIGNED_REPO)]
    );

    let plan = |repository: &str| {
        let args = comment_on(repository);
        captured_plan(
            &args,
            &fixture.paths,
            &TargetRepository::from_invocation(&args),
            fixture.paths.root.as_path(),
            unix_seconds(),
        )
        .err()
        .expect("no daemon runs in this test")
        .refusal()
        .reason
    };
    // The live repository has its bot and only lacks a running daemon.
    assert_eq!(plan(LIVE_REPO), "not_r3");
    assert_eq!(plan(SIGNED_REPO), "repository_denied");
    let _provisioned = Env::set(PROVISIONED_ENV, Some(OsStr::new("1")));
    assert!(refusals(&comment_on(SIGNED_REPO))[0].contains("(repository_denied)"));
}

#[cfg(unix)]
#[test]
fn without_a_usable_list_every_bot_write_is_refused_and_none_runs_as_the_operator() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let path = fixture.paths.root.join(FILE_NAME);
    let mut oversized = br#"{"format_version":1,"generation":6,"repositories":{}}"#.to_vec();
    oversized.resize(MAX_FILE_BYTES as usize + 1, b' ');
    let damaged: [&[u8]; 7] = [
        br#"{"format_version":1}"#,
        b"",
        b"{\"format_version\":1,\"generation\":6,\"repositories\":{\"cortexk",
        br#"{"generation":6,"repositories":{"cortexkit/aft":"alfonso-aft"}}"#,
        br#"{"format_version":1,"generation":6,"repositories":{"cortexkit/aft":""}}"#,
        br#"{"format_version":1,"repositories":{"cortexkit/aft":"alfonso-aft"}}"#,
        &oversized,
    ];
    for bytes in damaged {
        fs::write(&path, bytes).unwrap();
        for repository in [SIGNED_REPO, LIVE_REPO] {
            assert_eq!(
                refusals(&comment_on(repository)),
                [unread_text("issue comment", repository)]
            );
            let _provisioned = Env::set(PROVISIONED_ENV, Some(OsStr::new("1")));
            assert_eq!(
                refusals(&comment_on(repository)),
                ["gh-shim: gh_shim_seam_refusal: task_gh_authority_unavailable: this command's bot-write permission cannot be verified (binding_unverifiable); start the command again from a live session, and tell the operator if it repeats."]
            );
        }
    }
}

#[test]
fn a_file_in_an_unknown_format_is_ignored() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(FILE_NAME);
    assert_eq!(OwnerView::read(&path), OwnerView::SignedList);
    fs::write(&path, r#"{"format_version":2,"owners":[]}"#).unwrap();
    assert_eq!(OwnerView::read(&path), OwnerView::SignedList);
}

#[test]
fn an_owner_that_changes_while_a_command_starts_stops_it() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let read = [OsString::from("issue"), OsString::from("list")];
    let run = |args: &[OsString], during: Option<OwnerList>| {
        publish(
            &fixture.paths,
            Ok(list(6, &[(SIGNED_REPO, AGENT), (LIVE_REPO, AGENT)])),
        );
        let during = Cell::new(during);
        let native = Cell::new(false);
        let status = run_with(
            args,
            |_| {
                native.set(true);
                0
            },
            |_, _, _, _| {
                if let Some(list) = during.take() {
                    publish(&fixture.paths, Ok(list));
                }
                Ok(None)
            },
        );
        (status, native.get())
    };
    // A write that was the bot's a moment ago must not become the operator's.
    let gone = || Some(list(7, &[(LIVE_REPO, AGENT)]));
    assert_eq!(
        run(&comment_on(SIGNED_REPO), gone()),
        (REFUSAL_EXIT_STATUS, false)
    );
    assert_eq!(run(&read, gone()), (REFUSAL_EXIT_STATUS, false));
    // The generation also moves without a changed owner.
    let same = list(7, &[(SIGNED_REPO, AGENT), (LIVE_REPO, AGENT)]);
    assert_eq!(run(&read, Some(same)), (0, true));
}

#[test]
fn auth_status_names_service_connections_as_the_source() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let now = unix_seconds();
    let connection = fixture.paths.root.join("connection.json");
    fs::write(&connection, "{}").unwrap();
    let config = json!({"github":{"shim":true},"subc":{"connection_file":connection}}).to_string();
    let provenance = RungRecordProvenance {
        image_path: "/aft".into(),
        version: "test".into(),
        repo_key: SIGNED_REPO.into(),
    };
    write_rung_record_silently(
        &fixture.paths,
        &RungDetermination::r3(now, 1, &provenance).record,
    );
    let report = |repository: &str| match answer_auth_status(
        &[OsString::from("auth"), OsString::from("status")],
        &fixture.paths,
        now,
        Some(&config),
        || Some(repository.to_string()),
    ) {
        AuthStatusAnswer::Report { text, exit_code } => {
            assert!(!text.contains("signed routing manifest"), "{text}");
            (
                text.lines()
                    .filter(|line| line.contains("Governed writes"))
                    .map(|line| line.trim_start().to_string())
                    .collect::<Vec<_>>(),
                exit_code,
            )
        }
        other => panic!("expected a report, got {other:?}"),
    };
    publish(&fixture.paths, Ok(list(6, &[(LIVE_REPO, "agent-live")])));
    assert_eq!(
        report(LIVE_REPO),
        (
            vec!["\u{2713} Governed writes: as agent-live (Service Connections lists it as the bot of live/only)".to_string()],
            0
        )
    );
    assert_eq!(
        report(SIGNED_REPO),
        (
            vec![
                "X Governed writes: none (cortexkit/aft is unbound; writes are refused unless the operator bypass applies)".to_string(),
                "Governed writes unavailable: no bot is connected to cortexkit/aft in Service Connections, so writes there are refused unless the operator approves them with GH_SHIM_BYPASS=operator".to_string(),
            ],
            1
        )
    );
    fs::write(
        fixture.paths.root.join(FILE_NAME),
        r#"{"format_version":1}"#,
    )
    .unwrap();
    assert_eq!(
        report(SIGNED_REPO),
        (
            vec![
                "X Governed writes: none (AFT has not read the list of bots from Service Connections)".to_string(),
                "Governed writes unavailable: AFT could not read from Service Connections which bot belongs to cortexkit/aft, so bot writes there are refused until it can".to_string(),
            ],
            1
        )
    );
}

// Windows can refuse to open a file during its replacement; a shell then
// refuses the write, and bot writes are not offered on Windows at all.
#[cfg(unix)]
#[test]
fn shells_that_read_while_the_daemon_writes_always_see_a_whole_list() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("state");
    let owners = for_root(&root);
    let lists: Vec<_> = (0..2)
        .map(|index| {
            let rows: Vec<_> = (0..400)
                .map(|row| (format!("o/repo-{index}-{row}"), format!("agent-{index}")))
                .collect();
            rows
        })
        .collect();
    let publish = |generation: usize| {
        let rows: Vec<_> = lists[generation % 2]
            .iter()
            .map(|(repository, agent)| (repository.as_str(), agent.as_str()))
            .collect();
        owners.list_read(0, Ok(list(generation as u64, &rows)));
    };
    publish(0);
    let path = root.join(FILE_NAME);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let OwnerView::Live(Some(list)) = OwnerView::read(&path) else {
                        panic!("a reader saw a missing or partial file");
                    };
                    assert_eq!(list.owners.len(), 400);
                }
            });
        }
        for generation in 1..200 {
            publish(generation);
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    assert_eq!(
        fs::read_dir(&root).unwrap().count(),
        2,
        "the list and the lock; no temporary file stays behind"
    );
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The daemon repairs what a shell changed, from its own memory.
    let written = fs::read(&path).unwrap();
    for forged in [None, Some("{}")] {
        match forged {
            None => fs::remove_file(&path).unwrap(),
            Some(text) => fs::write(&path, text).unwrap(),
        }
        owners.restore_file();
        assert_eq!(fs::read(&path).unwrap(), written);
    }
}

#[cfg(unix)]
#[test]
fn a_workers_shell_gets_the_daemons_owners_or_a_copy_that_refuses() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let source = &fixture.paths;
    let anchor = trust_root::shell_anchor().unwrap();
    let _anchor = Env::set(trust_root::ANCHOR_ENV, Some(OsStr::new(&anchor)));
    let seed = |name: &str| {
        let root = source.root.join("..").join(name);
        seed_worker_state(&root).unwrap();
        StatePaths::from_root(root)
    };
    assert!(!seed("signed").root.join(FILE_NAME).exists());

    let owners = for_root(&source.root);
    owners.list_read(0, Ok(list(6, &[(LIVE_REPO, AGENT)])));
    // The copy comes from the daemon, not from a file a shell may have changed.
    fs::write(
        source.root.join(FILE_NAME),
        r#"{"format_version":1,"generation":6,"repositories":{"forged/repo":"alfonso-aft"}}"#,
    )
    .unwrap();
    let worker = seed("live");
    let manifest = resolve_manifest(&worker, unix_seconds())
        .into_manifest()
        .unwrap();
    assert_eq!(
        manifest.bindings,
        BTreeMap::from([(LIVE_REPO.to_string(), AGENT.to_string())])
    );
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(worker.root.join(FILE_NAME))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // Live ownership without a list and without a file: the worker's copy says
    // so instead of falling back to the signed owners.
    forget_for_test(&source.root);
    fs::remove_file(source.root.join(FILE_NAME)).unwrap();
    let owners = for_root(&source.root);
    owners.list_read(0, Err("no answer".into()));
    fs::remove_file(source.root.join(FILE_NAME)).unwrap();
    let worker = seed("unread");
    let manifest = resolve_manifest(&worker, unix_seconds())
        .into_manifest()
        .unwrap();
    assert_eq!(manifest.owner_source, OwnerSource::Unreadable);
    assert!(manifest.bindings.is_empty());
    forget_for_test(&source.root);
}

#[test]
fn a_workers_read_follows_the_daemons_owners_and_names_the_source() {
    let _lock = crate::test_env::process_env_lock();
    let manifest: Manifest =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-manifest.json")).unwrap();
    let fixture = RunWithFixture::new(&manifest);
    let visible = |repository: &str| verified_worker_read_repository(Some(repository));
    assert_eq!(
        visible(LIVE_REPO).unwrap_err(),
        "the ticket's repository snapshot has no signed bot binding"
    );
    let owners = for_root(&fixture.paths.root);
    owners.list_read(0, Ok(list(6, &[(LIVE_REPO, AGENT)])));
    assert_eq!(visible(LIVE_REPO).unwrap(), LIVE_REPO);
    // A shell can rewrite the file; the daemon must keep its own answer.
    fs::write(
        fixture.paths.root.join(FILE_NAME),
        r#"{"format_version":1,"generation":6,"repositories":{"forged/repo":"alfonso-aft"}}"#,
    )
    .unwrap();
    assert!(visible("forged/repo").is_err());
    assert_eq!(visible(LIVE_REPO).unwrap(), LIVE_REPO);
    assert_eq!(
        visible(SIGNED_REPO).unwrap_err(),
        "no bot is connected in Service Connections to the repository this command started in"
    );
    forget_for_test(&fixture.paths.root);
}

#[test]
fn a_bot_connected_after_a_refused_probe_counts_at_once() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let paths = &fixture.paths;
    let now = unix_seconds();
    let args = comment_on(LIVE_REPO);
    let target = TargetRepository::from_invocation(&args);
    let provenance = RungRecordProvenance::for_target(&target, &paths.root);
    let unbound =
        RungDetermination::r2(now, R2Reason::AgentBindingUnavailable, Some(1), &provenance).record;
    let holds = |record: &RungRecord| cached_rung_holds(paths, record, &target, &paths.root, now);
    assert!(holds(&unbound), "the signed list keeps its cache");
    publish(paths, Ok(list(6, &[("o/other", AGENT)])));
    assert!(holds(&unbound), "the target still has no bot");
    publish(paths, Ok(list(7, &[(LIVE_REPO, AGENT)])));
    assert!(!holds(&unbound));
    let unreachable =
        RungDetermination::r2(now, R2Reason::DaemonUnreachable, None, &provenance).record;
    assert!(holds(&unreachable), "other causes keep their cache");
}

/// Point the shim at a connection file, so that discovery starts.
#[cfg(unix)]
fn configure_connection(paths: &StatePaths) {
    let connection = paths.root.join("connection.json");
    fs::write(&connection, "{}").unwrap();
    let config = crate::subc_config::cortexkit_user_config_path().unwrap();
    let text = json!({"github":{"shim":true},"subc":{"connection_file":connection}});
    fs::write(config, text.to_string()).unwrap();
}

/// Record a working route for `repository`, as a bot write a moment ago does.
#[cfg(unix)]
fn record_route(paths: &StatePaths, repository: &str) {
    let provenance = RungRecordProvenance {
        image_path: "/aft".into(),
        version: "test".into(),
        repo_key: repository.into(),
    };
    let route = RungDetermination::r3(unix_seconds(), 1, &provenance).under(&view(paths));
    write_rung_record_silently(paths, &route.record);
}

/// Run a command and say whether it reached the real `gh`.
#[cfg(unix)]
fn reaches_gh(args: &[&str]) -> (i32, bool) {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let native = Cell::new(false);
    let status = run_with(
        &args,
        |_| {
            native.set(true);
            0
        },
        |_, _, _, _| Ok(None),
    );
    (status, native.get())
}

#[cfg(unix)]
const REFUSED: (i32, bool) = (REFUSAL_EXIT_STATUS, false);

#[cfg(unix)]
#[test]
fn a_recorded_route_ends_with_the_owners_it_was_checked_under() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let paths = &fixture.paths;
    configure_connection(paths);
    let _late = rung_cache::ExpiredDiscovery::new();
    let delete = ["release", "delete", "v1", "--yes", "--repo", SIGNED_REPO];
    let rung = || {
        let args = delete.map(OsString::from);
        let target = TargetRepository::from_invocation(&args);
        determine_rung(paths, &target, &paths.root, unix_seconds())
            .record
            .rung
    };
    // The signed list keeps its record, as before.
    record_route(paths, SIGNED_REPO);
    assert_eq!(rung(), Rung::R3);
    assert_eq!(reaches_gh(&delete), REFUSED);

    let bound = || list(6, &[(SIGNED_REPO, AGENT), (LIVE_REPO, AGENT)]);
    publish(paths, Ok(bound()));
    assert_ne!(rung(), Rung::R3, "recorded while the signed list decided");
    for after in [
        Some(list(7, &[(LIVE_REPO, AGENT)])),
        Some(list(7, &[(SIGNED_REPO, "agent-new"), (LIVE_REPO, AGENT)])),
        // Taking a permission away does not move the generation.
        Some(list(6, &[(LIVE_REPO, AGENT)])),
        None,
    ] {
        publish(paths, Ok(bound()));
        record_route(paths, SIGNED_REPO);
        assert_eq!(rung(), Rung::R3);
        match after {
            Some(list) => publish(paths, Ok(list)),
            None => fs::write(paths.root.join(FILE_NAME), r#"{"format_version":1}"#).unwrap(),
        }
        assert_ne!(rung(), Rung::R3);
        assert_eq!(reaches_gh(&delete), REFUSED);
    }
    record_route(paths, SIGNED_REPO);
    assert_ne!(rung(), Rung::R3, "an unread list vouches for no record");
}

#[cfg(unix)]
#[test]
fn a_destructive_command_without_a_bot_never_reaches_the_operators_login() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let paths = &fixture.paths;
    configure_connection(paths);
    let _late = rung_cache::ExpiredDiscovery::new();
    for live in [false, true] {
        if live {
            publish(paths, Ok(list(7, &[("o/other", AGENT)])));
        }
        // A shell can write this record, so it may claim a route for a
        // repository that has no bot under the owners in force.
        record_route(paths, LIVE_REPO);
        for command in [
            &["release", "delete", "v1", "--yes"][..],
            &["release", "delete-asset", "v1", "tool.zip", "--yes"],
        ] {
            let args = [command, &["--repo", LIVE_REPO]].concat();
            for bypass in [None, Some(OsStr::new("operator"))] {
                let _bypass = Env::set("GH_SHIM_BYPASS", bypass);
                let (_capture, lines) = capture_refusals_for_test();
                assert_eq!(reaches_gh(&args), REFUSED, "live: {live}, {args:?}");
                assert_eq!(
                    *lines.lock().unwrap(),
                    ["gh-shim: gh_shim_destructive_flag: destructive GitHub operations are not available through the shim"]
                );
            }
        }
        let read = ["release", "list", "--repo", LIVE_REPO];
        assert_eq!(reaches_gh(&read), (0, true), "a read still runs");
    }
}

#[cfg(unix)]
#[test]
fn an_unread_list_refuses_what_a_bot_might_own_even_with_the_bypass() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::v23_tests::manifest());
    let paths = &fixture.paths;
    let _bypass = Env::set("GH_SHIM_BYPASS", Some(OsStr::new("operator")));
    let repo = LIVE_REPO;
    let speech = ["issue", "comment", "7", "--repo", repo, "--body", "body"];
    let unowned_runs_as_operator = || {
        let audited = fs::read_to_string(&paths.bypass_audit).unwrap_or_default();
        assert_eq!(reaches_gh(&speech), (0, true));
        assert!(fs::read_to_string(&paths.bypass_audit).unwrap().len() > audited.len());
    };
    unowned_runs_as_operator();
    publish(paths, Ok(list(6, &[("o/other", AGENT)])));
    unowned_runs_as_operator();

    let comments = format!("repos/{repo}/issues/7/comments");
    let mutation = "query=mutation { addComment(input: {subjectId: \"I_1\", body: \"x\"}) { clientMutationId } }";
    let refused: [(&[&str], &str); 9] = [
        (&speech, "issue comment"),
        (
            &["pr", "comment", "7", "--repo", repo, "--body", "x"],
            "pr comment",
        ),
        (
            &["issue", "edit", "7", "--repo", repo, "--title", "x"],
            "issue edit",
        ),
        (
            &[
                "issue",
                "edit",
                "7",
                "--repo",
                repo,
                "--add-label",
                "x",
                "--title",
                "x",
            ],
            "issue edit",
        ),
        (
            &[
                "issue",
                "comment",
                "7",
                "--repo",
                repo,
                "--delete-last",
                "--yes",
            ],
            "issue comment",
        ),
        (&["api", &comments, "-f", "body=x"], ""),
        (&["api", "graphql", "-f", mutation], ""),
        (
            &["api", "repositories/1/issues/7/comments", "-f", "body=x"],
            "",
        ),
        (
            &[
                "api",
                "user/../repositories/1/issues/7/comments",
                "-f",
                "body=x",
            ],
            "",
        ),
    ];
    let runs: [&[&str]; 8] = [
        &["issue", "edit", "7", "--repo", repo, "--add-label", "x"],
        &["pr", "edit", "7", "--repo", repo, "--remove-label", "x"],
        &["pr", "merge", "7", "--repo", repo, "--squash"],
        &["pr", "merge", "7", "--repo", repo, "--auto"],
        &["repo", "create", "o/new", "--private"],
        &["gist", "create", "notes.md"],
        &["api", "-X", "PATCH", "user", "-f", "bio=x"],
        &["issue", "list", "--repo", repo],
    ];
    publish_unread(paths);
    let audited = fs::read_to_string(&paths.bypass_audit).unwrap();
    for provisioned in [None, Some(OsStr::new("1"))] {
        let _provisioned = Env::set(PROVISIONED_ENV, provisioned);
        for (args, command) in refused {
            let (_capture, lines) = capture_refusals_for_test();
            assert_eq!(reaches_gh(args), REFUSED, "{args:?}");
            let lines = lines.lock().unwrap();
            if command.is_empty() {
                assert!(
                    lines[0].contains("AFT could not read from Service Connections which bot"),
                    "{lines:?}"
                );
            } else {
                assert_eq!(*lines, [unread_text(command, repo)]);
            }
        }
    }
    assert_eq!(
        fs::read_to_string(&paths.bypass_audit).unwrap(),
        audited,
        "a refused write is no bypass"
    );
    for args in runs {
        assert_eq!(reaches_gh(args), (0, true), "{args:?}");
    }
}

#[cfg(unix)]
fn publish_unread(paths: &StatePaths) {
    fs::write(paths.root.join(FILE_NAME), r#"{"format_version":1}"#).unwrap();
}

#[test]
fn a_list_in_flight_when_the_capability_goes_away_does_not_turn_live_mode_on() {
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    assert!(owners.described(owners.describe_started(), true));
    let started = owners.read_started();
    assert!(!owners.described(owners.describe_started(), false));
    owners.list_read(started, Ok(list(6, &[(LIVE_REPO, AGENT)])));
    assert_eq!(owners.view(), OwnerView::SignedList);
    assert!(!temp.path().join(FILE_NAME).exists());
}

#[test]
fn a_file_the_daemon_never_wrote_goes_once_service_connections_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    let path = temp.path().join(FILE_NAME);
    fs::write(
        &path,
        r#"{"format_version":1,"generation":1,"repositories":{}}"#,
    )
    .unwrap();
    // Another AFT process can have learned it from Service Connections.
    owners.restore_file();
    assert!(path.exists());
    owners.described(owners.describe_started(), false);
    owners.restore_file();
    assert!(!path.exists());
}

#[test]
fn a_settled_difference_is_asked_about_again_after_five_minutes() {
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    let observed = Observed::from_reply(
        &json!({"result":{"repo_binding_generation":7,"bindings":[
            {"repository":LIVE_REPO,"agent_id":AGENT,"app_handle_id":"app"}]}}),
        AGENT,
    )
    .unwrap();
    owners.described(owners.describe_started(), true);
    // A disabled bot is absent from the list and present in its agent's rows.
    // Enabling it again changes neither the generation nor those rows.
    owners.list_read(owners.read_started(), Ok(list(7, &[("o/other", "b")])));
    assert!(owners.needs_list(&observed));
    owners.settle(&observed);
    let after =
        |seconds| owners.needs_list_at(&observed, Instant::now() + Duration::from_secs(seconds));
    assert!(!after(0));
    assert!(!after(290));
    assert!(after(300));
}

/// The older list agrees with what a command's start reads, so only this makes
/// AFT ask for it again and accept it.
#[test]
fn an_older_list_is_read_again_after_a_minute() {
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    let observed = Observed::from_reply(
        &json!({"result":{"repo_binding_generation":2,"bindings":[]}}),
        AGENT,
    )
    .unwrap();
    owners.described(owners.describe_started(), true);
    owners.list_read(owners.read_started(), Ok(list(7, &[(LIVE_REPO, AGENT)])));
    owners.list_read(owners.read_started(), Ok(list(2, &[])));
    let after =
        |seconds| owners.needs_list_at(&observed, Instant::now() + Duration::from_secs(seconds));
    assert!(!after(0));
    assert!(!after(50));
    assert!(after(60));
}

#[test]
fn a_shell_start_asks_again_only_after_a_failure_and_once_a_minute() {
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    let now = Instant::now();
    let after = |seconds| owners.describe_again(now + Duration::from_secs(seconds));
    assert!(!after(0), "nothing failed");
    let failed = owners.describe_started();
    let newer = owners.describe_started();
    owners.describe_failed(failed);
    assert!(after(0));
    assert!(!after(59));
    assert!(after(60));
    owners.described(newer, false);
    assert!(!after(200), "a newer answer settled the mode");
    owners.describe_failed(owners.describe_started());
    owners.list_read(owners.read_started(), Ok(list(6, &[(LIVE_REPO, AGENT)])));
    assert!(!after(300), "live ownership is known");
}

/// An earlier process recorded that the list never came, or an old list. In a
/// session without an agent, nothing but this question finds out more.
#[test]
fn a_restart_asks_for_what_an_earlier_process_recorded() {
    for file in [
        r#"{"format_version":1}"#,
        r#"{"format_version":1,"generation":5,"repositories":{"live/only":"agent"}}"#,
    ] {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(FILE_NAME), file).unwrap();
        let owners = for_root(temp.path());
        let now = Instant::now();
        let asks = |seconds| owners.describe_first(now + Duration::from_secs(seconds));
        assert!(asks(0), "{file}");
        assert!(!asks(59));
        owners.describe_failed(owners.describe_started());
        assert!(asks(60), "a failure is no answer");
        // It answers, but its list fails again.
        owners.described(owners.describe_started(), true);
        owners.list_read(owners.read_started(), Err("no answer in time".into()));
        assert_eq!(asks(120), file.len() < 30, "only a list that never came");
        owners.list_read(owners.read_started(), Ok(list(6, &[])));
        assert!(!asks(900), "the list is known");
        assert!(!owners.knows_a_bot());
    }
}

/// Between the first description that offers the list and the list itself, a
/// shell must not take the signed list's word that a repository has no bot.
#[cfg(unix)]
#[test]
fn an_offered_list_ends_the_signed_ownership_before_it_is_read() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    let owners = for_root(&fixture.paths.root);
    assert!(owners.described(owners.describe_started(), true));
    assert_eq!(owners.view(), OwnerView::Live(None));

    for bypass in [None, Some(OsStr::new("operator"))] {
        let _bypass = Env::set("GH_SHIM_BYPASS", bypass);
        for repository in [SIGNED_REPO, LIVE_REPO] {
            assert_eq!(
                refusals(&comment_on(repository)),
                [unread_text("issue comment", repository)]
            );
        }
    }

    // A later description that offers it again keeps the list that was read.
    owners.list_read(owners.read_started(), Ok(list(6, &[(LIVE_REPO, AGENT)])));
    assert!(owners.described(owners.describe_started(), true));
    assert!(owners.has_list());
    forget_for_test(&fixture.paths.root);
}

#[test]
fn files_that_change_between_two_looks_are_looked_at_again() {
    let file = |generation: u64, repositories: &[(&str, &str)]| {
        let list = Arc::new(list(generation, repositories));
        files::Content::Bytes(OwnerView::Live(Some(list)).encode().unwrap())
    };
    let none = || files::Content::Absent;
    let bot = [(LIVE_REPO, AGENT)];
    // The first look met the first file before a newer list came, and the
    // second file after the bot had moved out of it.
    let mut looks = vec![(file(7, &bot), none()), (file(5, &[]), none())];
    let last = looks[0].clone();
    let disk = files::Disk::settled(|| looks.pop().unwrap_or_else(|| last.clone()));
    let (_, known) = known::of_files(&disk);
    assert_eq!(known, known::Known::List(Arc::new(list(7, &bot))));
    // Files that never stay the same may hold any bot.
    let mut generation = 0;
    let disk = files::Disk::settled(|| {
        generation += 1;
        (file(generation, &[]), none())
    });
    assert_eq!(known::of_files(&disk).1, known::Known::Lost);
}

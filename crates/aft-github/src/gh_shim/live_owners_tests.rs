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
            panic!("the signed list stays active");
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

    // A damaged list is explained from its last valid copy, with live owners.
    fs::write(&paths.manifest, "damaged").unwrap();
    let ManifestResolution::Regressed { manifest, .. } = resolve_manifest(paths, now) else {
        panic!("a damaged list regresses");
    };
    assert_eq!((manifest.owner_source, manifest.bindings), live);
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
    let reason =
        "whose bot is unknown (AFT could not read the list of bots from Service Connections)";
    for bytes in damaged {
        fs::write(&path, bytes).unwrap();
        for repository in [SIGNED_REPO, LIVE_REPO] {
            assert_eq!(
                refusals(&comment_on(repository)),
                [unbound_text(reason, repository)]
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
                "Governed writes unavailable: AFT could not read from Service Connections which bot belongs to cortexkit/aft, so writes there are refused unless the operator approves them with GH_SHIM_BYPASS=operator".to_string(),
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
        1,
        "no temporary file stays behind"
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

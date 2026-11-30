use super::v22_tests::{args, binding, EnvGuard};
use super::*;

const HEAD_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const NUMBER_ROWS: &[(&str, [&str; 2], &[&str])] = &[
    ("pr close", ["pr", "close"], &[]),
    ("pr reopen", ["pr", "reopen"], &[]),
    ("pr comment", ["pr", "comment"], &["--body", "test"]),
    (
        "pr comment",
        ["pr", "comment"],
        &["--edit-last", "--body", "test"],
    ),
    ("pr review", ["pr", "review"], &["--approve"]),
    ("pr ready", ["pr", "ready"], &[]),
    ("pr ready", ["pr", "ready"], &["--undo"]),
    ("pr edit", ["pr", "edit"], &["--title", "test"]),
    (
        "pr enqueue",
        ["pr", "merge"],
        &["--auto", "--match-head-commit", HEAD_SHA],
    ),
    ("pr dequeue", ["pr", "dequeue"], &[]),
    (
        "issue close",
        ["issue", "close"],
        &["--reason", "completed"],
    ),
    ("issue reopen", ["issue", "reopen"], &[]),
    ("issue comment", ["issue", "comment"], &["--body", "test"]),
    (
        "issue comment",
        ["issue", "comment"],
        &["--edit-last", "--body", "test"],
    ),
    ("issue edit", ["issue", "edit"], &["--title", "test"]),
    (
        "issue reaction",
        ["issue", "reaction"],
        &["--reaction", "+1"],
    ),
];

fn argv(head: [&str; 2], target: &str, flags: &[&str]) -> Vec<OsString> {
    let mut raw = vec!["-R", "cortexkit/aft", head[0], head[1], target];
    raw.extend_from_slice(flags);
    args(&raw)
}

#[test]
fn every_governed_number_tuple_sends_the_same_wire_for_equivalent_targets() {
    let manifest = v23_tests::manifest();
    let rung = RungDetermination::r3(
        100,
        manifest.manifest_version,
        &tests::test_rung_provenance(),
    );
    let declared: BTreeSet<_> = manifest.tiers[&Tier::Governed]
        .iter()
        .map(TupleDecl::tuple)
        .filter(|tuple| {
            (tuple.starts_with("pr ") || tuple.starts_with("issue "))
                && manifest.canonicalization[*tuple].target_fields == ["number"]
        })
        .collect();
    assert_eq!(
        declared,
        NUMBER_ROWS.iter().map(|(tuple, _, _)| *tuple).collect()
    );

    for &(expected_action, head, flags) in NUMBER_ROWS {
        let wire = |target: &str| {
            let argv = argv(head, target, flags);
            let Classification::Governed { tuple, canonical } = classify(&argv, &manifest, "linux")
            else {
                panic!("{argv:?} must be governed");
            };
            assert_eq!(tuple, expected_action, "{argv:?}");
            let request =
                canonicalize_governed(&argv, &tuple, &canonical, manifest.manifest_version)
                    .unwrap_or_else(|error| panic!("{argv:?}: {error}"));
            governed_wire_request(&rung.record, "alfonso-aft", request)
        };
        let plain = wire("12");
        let number = plain.get("number").unwrap_or(&plain["target"]["number"]);
        let queue = matches!(expected_action, "pr enqueue" | "pr dequeue");
        let expected = if queue { json!(12) } else { json!("12") };
        assert_eq!(*number, expected, "{expected_action}: {plain}");
        let segment = if head[0] == "pr" { "pull" } else { "issues" };
        for target in [" \t12 ", "#12"] {
            assert_eq!(wire(target), plain, "{expected_action} {target:?}");
        }
        for suffix in [
            "",
            "/files/abc",
            "?tab=files",
            "#issuecomment-1",
            "/?q=1#note",
        ] {
            let url = format!("https://github.com/CortexKit/AFT/{segment}/12{suffix}");
            assert_eq!(wire(&url), plain, "{expected_action} {url}");
        }
        let padded = wire("0012");
        let number = padded.get("number").unwrap_or(&padded["target"]["number"]);
        let expected = if queue { json!(12) } else { json!("0012") };
        assert_eq!(*number, expected, "{expected_action}: {padded}");
        let url = format!("https://github.com/cortexkit/aft/{segment}/0012");
        for target in [" \t0012 ", "#0012", &url] {
            assert_eq!(wire(target), padded, "{expected_action} {target:?}");
        }
    }
}

#[test]
fn invalid_number_targets_are_refused_in_dispatch_before_relay() {
    let _lock = crate::test_env::process_env_lock();
    let _bypass = EnvGuard::set("GH_SHIM_BYPASS", None);
    let manifest = v23_tests::manifest();
    let rung = RungDetermination::r3(
        100,
        manifest.manifest_version,
        &tests::test_rung_provenance(),
    );
    let directory = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(directory.path().to_path_buf());
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(1),
    };
    let (_capture, lines) = capture_refusals_for_test();

    for &(action, head, flags) in NUMBER_ROWS {
        let dispatch = |target: &str| {
            let argv = argv(head, target, flags);
            let classification = classify(&argv, &manifest, "linux");
            assert!(
                matches!(&classification, Classification::Governed { tuple, .. } if tuple == action)
            );
            assert_eq!(
                dispatch_r3_with_relay_at(
                    &argv,
                    classification,
                    &manifest,
                    &paths,
                    &rung.record,
                    &binding(),
                    100,
                    |_| panic!("{argv:?} must not reach upstream gh"),
                    &relay,
                    directory.path(),
                ),
                REFUSAL_EXIT_STATUS,
                "{argv:?}"
            );
            std::mem::take(&mut *lines.lock().unwrap())
        };
        // A valid request reaches the relay's missing-session refusal; an
        // invalid one returns the target error without needing a session.
        assert_eq!(
            dispatch("12"),
            [refusal_line(
                RefusalCode::UnboundIdentity,
                NO_AGENT_SESSION_TEXT
            )]
        );
        fs::remove_file(&paths.seam_state).expect("the relay records its start for a valid target");
        let (segment, other) = if head[0] == "pr" {
            ("pull", "issues")
        } else {
            ("issues", "pull")
        };
        for target in [
            "check/1.23.9".into(),
            format!("https://github.com/cortexkit/aft/{other}/12"),
            format!("https://example.com/cortexkit/aft/{segment}/12"),
            format!("http://github.com/cortexkit/aft/{segment}/12"),
            format!("https://github.com/cortexkit/aft/{segment}/abc"),
            "0".into(),
            "18446744073709551616".into(),
        ] {
            let expected = if matches!(action, "pr enqueue" | "pr dequeue") {
                "Queue commands need exactly one pull request number or URL.".into()
            } else {
                format!("{target}: not a number or https://github.com/<owner>/<repo>/{segment}/<number> URL")
            };
            assert_eq!(
                dispatch(&target),
                [refusal_line(RefusalCode::Unclassified, &expected)],
                "{action}: {target}"
            );
        }
        let target = format!("https://github.com/cortexkit/other/{segment}/12");
        let subject = if matches!(action, "pr enqueue" | "pr dequeue" | "pr edit") {
            "pull request"
        } else {
            "thread"
        };
        assert_eq!(
            dispatch(&target),
            [refusal_line(
                RefusalCode::Unclassified,
                &format!("the {subject} URL names cortexkit/other but --repo names cortexkit/aft")
            )],
            "{action}: {target}"
        );
        assert!(
            !paths.seam_state.exists(),
            "{action}: invalid target reached the relay"
        );
    }
}

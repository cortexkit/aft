use super::*;
use crate::gh_shim::tests::{connect_no_bot, ScopedTestEnvVar as Env};

const ISSUE_COMMENT: &str = "repos/Test-Org/unbound/issues/comments/123";
const PULL_COMMENT: &str = "repos/Test-Org/unbound/pulls/comments/456";
const ISSUE_TUPLE: &str = "api:DELETE:/repos/*/*/issues/comments/*";
const PULL_TUPLE: &str = "api:DELETE:/repos/*/*/pulls/comments/*";

struct Fixture {
    paths: StatePaths,
    _env: Vec<Env>,
    _home: tempfile::TempDir,
    _guard: crate::test_env::GhShimStateGuard,
    _config: crate::gh_shim::user_config::fixture::OptIn,
}

impl Fixture {
    fn new() -> Self {
        let guard = crate::test_env::gh_shim_state_guard();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap();
        let mut env = vec![Env::set("GH_SHIM_BYPASS", Some("operator"))];
        for key in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
            env.push(Env::set(key, Some(home_path)));
        }
        for key in [
            "GH_REPO",
            "GH_HOST",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GH_CONFIG_DIR",
            "AFT_GH_SHIM_WORKER",
            "AFT_GH_SHIM_AUTOMATIC",
            "AFT_GH_READ_SOCKET",
            "AFT_GH_READ_CAPABILITY_FILE",
            "AFT_GH_SHIM_TICKET",
            "AFT_GH_WORKER_WRITE_POLICY",
            "AFT_GH_SPEECH_PROVISIONED",
            "AFT_GH_SPEECH_START_VIEW",
        ] {
            env.push(Env::set(key, None));
        }
        let paths = StatePaths::from_process();
        connect_no_bot(&paths);
        Self {
            paths,
            _env: env,
            _home: home,
            _guard: guard,
            _config: crate::gh_shim::user_config::fixture::OptIn::new(),
        }
    }

    /// The status, what reached the fake `gh`, and the refusals. Never spawns a
    /// real `gh` or touches the network.
    fn run(&self, raw: &[&str]) -> (i32, Option<Vec<String>>, Vec<String>) {
        let (_guard, lines) = capture_refusals_for_test();
        let mut forwarded = None;
        let status = run_with(
            &argv(raw),
            |args| {
                forwarded = Some(
                    args.iter()
                        .map(|arg| arg.to_str().unwrap().to_owned())
                        .collect(),
                );
                23
            },
            |_, _, _, _| Ok(None),
        );
        let lines = lines.lock().unwrap().clone();
        (status, forwarded, lines)
    }

    /// Refused with exit 86, nothing sent to `gh`, no audit line, and not even
    /// classified as an operator row that could be offered a bypass.
    fn refuses(&self, args: &[&str], reason: &str) {
        let (status, forwarded, lines) = self.run(args);
        assert_eq!(forwarded, None, "{args:?} reached gh");
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{args:?}: {lines:?}");
        assert!(
            matches!(lines.as_slice(), [line] if line.contains(reason) && !line.contains("gh_shim_admin_tier")),
            "{args:?}: {lines:?}"
        );
        assert!(!self.paths.bypass_audit.exists());
    }
}

fn argv(raw: &[&str]) -> Vec<OsString> {
    raw.iter().map(OsString::from).collect()
}

#[test]
fn harmful_comments_run_as_the_operator_and_leave_an_audit_line() {
    let fixture = Fixture::new();
    let slashed_issue = format!("/{ISSUE_COMMENT}");
    let slashed_pull = format!("/{PULL_COMMENT}");
    for (index, (raw, tuple)) in [
        (vec!["api", "-X", "DELETE", ISSUE_COMMENT], ISSUE_TUPLE),
        (vec!["api", "-X", "DELETE", PULL_COMMENT], PULL_TUPLE),
        (vec!["api", "-XDELETE", &slashed_issue], ISSUE_TUPLE),
        (vec!["api", "--method=DELETE", &slashed_pull], PULL_TUPLE),
        (
            vec!["api", ISSUE_COMMENT, "--method", "delete"],
            ISSUE_TUPLE,
        ),
        (
            vec!["api", "-X=DELETE", PULL_COMMENT, "--jq", ".id"],
            PULL_TUPLE,
        ),
        (
            vec![
                "api",
                "--silent",
                "-H",
                "Accept: application/vnd.github+json",
                "--header=X-GitHub-Api-Version: 2022-11-28",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
            ],
            ISSUE_TUPLE,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, forwarded, lines) = fixture.run(&raw);
        assert_eq!((status, lines), (23, Vec::new()), "{raw:?}");
        let mut expected: Vec<_> = raw.iter().map(|arg| arg.to_string()).collect();
        expected.extend(["--hostname", "github.com"].map(String::from));
        assert_eq!(forwarded, Some(expected), "{raw:?}");
        let records = read_bypass_audit(&fixture.paths).0.unwrap();
        assert_eq!(records.len(), index + 1);
        assert_eq!(records[index]["repository"], "test-org/unbound");
        assert_eq!(records[index]["tuple"], tuple);
    }

    for platform in ["macos", "linux", "windows"] {
        for (endpoint, tuple) in [(ISSUE_COMMENT, ISSUE_TUPLE), (PULL_COMMENT, PULL_TUPLE)] {
            let classification = classify(
                &argv(&["api", "-X", "DELETE", endpoint]),
                &list_in_force(&fixture.paths).unwrap(),
                platform,
            );
            assert!(
                matches!(classification, Classification::Governed { tuple: ref found, .. } if found == tuple),
                "{platform} {endpoint}: {classification:?}"
            );
        }
    }
}

#[test]
fn without_the_marker_on_a_repository_without_a_bot_the_operator_way_out_is_named() {
    let fixture = Fixture::new();
    let manifest = list_in_force(&fixture.paths).unwrap();
    let _env = Env::set("GH_SHIM_BYPASS", None);
    for (raw, tuple) in [
        (vec!["api", "-X", "DELETE", ISSUE_COMMENT], ISSUE_TUPLE),
        (vec!["api", "-X", "DELETE", PULL_COMMENT], PULL_TUPLE),
        (
            vec!["api", "--method", "DELETE", ISSUE_COMMENT],
            ISSUE_TUPLE,
        ),
    ] {
        // Classified as bot speech first; the unbound target then refuses it
        // and names the operator bypass because no bot owns the repository.
        assert!(
            matches!(classify(&argv(&raw), &manifest, current_platform()), Classification::Governed { tuple: ref found, .. } if found == tuple),
            "{raw:?}"
        );
        let (status, forwarded, lines) = fixture.run(&raw);
        assert_eq!((status, forwarded), (REFUSAL_EXIT_STATUS, None), "{raw:?}");
        assert!(
            matches!(lines.as_slice(), [line] if line.starts_with("gh-shim: gh_shim_unbound_target:") && line.contains("GH_SHIM_BYPASS=operator")),
            "{raw:?}: {lines:?}"
        );
    }
    assert!(!fixture.paths.bypass_audit.exists());
}

#[test]
fn comment_deletion_is_always_refused_for_a_worker() {
    let fixture = Fixture::new();
    for endpoint in [ISSUE_COMMENT, PULL_COMMENT] {
        {
            let _env = Env::set("AFT_GH_SHIM_WORKER", Some("1"));
            // A write from a marked shell is refused at the worker-write gate
            // before dispatch; every worker refusal refuses it.
            fixture.refuses(&["api", "-X", "DELETE", endpoint], "gh_shim_worker_");
            let _no_bypass = Env::set("GH_SHIM_BYPASS", None);
            fixture.refuses(&["api", "-X", "DELETE", endpoint], "gh_shim_worker_");
        }
        {
            let _env = Env::set("AFT_GH_WORKER_WRITE_POLICY", Some("1"));
            fixture.refuses(&["api", "-X", "DELETE", endpoint], "gh_shim_worker_");
        }
        {
            // A socket for brokered reads also marks a worker, even when the
            // daemon cannot be asked about the session.
            let _env = Env::set("AFT_GH_READ_SOCKET", Some("/nonexistent/read.sock"));
            fixture.refuses(&["api", "-X", "DELETE", endpoint], "gh_shim_worker_");
        }
        {
            // Bot path (no bypass) from a marked worker shell on a repository
            // with a bot: refused too.
            let _worker = Env::set("AFT_GH_SHIM_WORKER", Some("1"));
            let _no_bypass = Env::set("GH_SHIM_BYPASS", None);
            crate::gh_shim::live_owners::decide_for_test(
                &fixture.paths.root,
                Some(&json!({
                    "format_version": 1,
                    "generation": 2,
                    "repositories": {"test-org/unbound": "bot-agent"},
                })),
            );
            fixture.refuses(&["api", "-X", "DELETE", endpoint], "gh_shim_worker_");
            connect_no_bot(&fixture.paths);
        }
    }
}

#[test]
fn other_deletes_and_odd_spellings_are_refused_with_and_without_the_marker() {
    let fixture = Fixture::new();
    let repo = "repos/test-org/unbound";
    let cases: Vec<(Vec<String>, &str)> = {
        let mut cases: Vec<(Vec<String>, &'static str)> = Vec::new();
        fn push(
            cases: &mut Vec<(Vec<String>, &'static str)>,
            words: &[&str],
            reason: &'static str,
        ) {
            cases.push((words.iter().map(|word| word.to_string()).collect(), reason));
        }
        for path in [
            format!("{repo}/issues/comments/abc"),
            format!("{repo}/issues/comments/123a"),
            format!("{repo}/issues/comments/-1"),
            format!("{repo}/issues/comments/1.5"),
            format!("{repo}/issues/comments/%31%32%33"),
            format!("{repo}/issues/comments/123%2F456"),
            format!("{repo}/pulls/comments/abc"),
            format!("{repo}/pulls/../issues/comments/123"),
            format!("{repo}/./issues/comments/123"),
            format!("{repo}/issues//comments/123"),
            format!("{repo}/issues/%63omments/123"),
            format!("{repo}/Issues/comments/123"),
            format!("{repo}/issues/Comments/123"),
            format!("//repos/test-org/unbound/issues/comments/123"),
            format!("{ISSUE_COMMENT}?x=1"),
            format!("{ISSUE_COMMENT}#x"),
            format!("{PULL_COMMENT}?"),
            "repos/Test-Org/unbound/issues/comments/{id}".to_string(),
        ] {
            push(
                &mut cases,
                &["api", "-X", "DELETE", &path],
                "gh_shim_unclassified",
            );
        }
        for path in [
            "repos/{owner}/{repo}/issues/comments/123",
            "repos/:owner/:repo/pulls/comments/456",
        ] {
            push(
                &mut cases,
                &["api", "-X", "DELETE", path],
                "gh_shim_workflow_approval_refused",
            );
        }
        for args in [
            // Body fields and --input in any spelling.
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "-f", "body=x"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "-Fbody=x"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "--field", "body=x"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "--raw-field=body=x"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "--input", "-"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "--input=-"],
            vec!["api", "--input", "-", "-X", "DELETE", ISSUE_COMMENT],
            vec!["api", ISSUE_COMMENT, "-fbody=x", "-XDELETE"],
            // Another host, another login, or a hidden method.
            vec![
                "api",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
                "--hostname",
                "example.com",
            ],
            vec!["api", "-X", "DELETE", PULL_COMMENT, "--hostname=github.com"],
            vec![
                "api",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
                "-H",
                "Authorization: token x",
            ],
            vec![
                "api",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
                "-H",
                "X-HTTP-Method-Override: GET",
            ],
            vec![
                "api",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
                "-H",
                "Content-Type: application/json",
            ],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "-H", "Accept"],
            // Unknown, bundled or repeated flags.
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, "--unknown"],
            vec!["api", "-X", "DELETE", "-X", "GET", ISSUE_COMMENT],
            vec!["api", "-X", "DELETE", "-X", "DELETE", ISSUE_COMMENT],
            vec!["api", "-iXDELETE", ISSUE_COMMENT],
            vec!["api", "-XDELETE", "-i", ISSUE_COMMENT, "--cache", "1h"],
            vec!["api", "-X", "DELETE", ISSUE_COMMENT, ISSUE_COMMENT],
            vec!["api", "-X", "DELETE", "-", ISSUE_COMMENT],
            // A flag in front of `api` isn't part of an admitted request.
            vec![
                "--repo",
                "test-org/unbound",
                "api",
                "-X",
                "DELETE",
                ISSUE_COMMENT,
            ],
        ] {
            push(&mut cases, &args, "gh_shim_unclassified");
        }
        cases
    };

    for bypass in [Some("operator"), None] {
        let _env = Env::set("GH_SHIM_BYPASS", bypass);
        for (words, reason) in &cases {
            let raw: Vec<&str> = words.iter().map(String::as_str).collect();
            fixture.refuses(&raw, reason);
        }
    }
}

/// A DELETE outside the two comment endpoints keeps the route and answer it
/// had before this module existed, in a repository with a bot and without one.
#[test]
fn neighbouring_deletes_keep_their_old_answer_with_or_without_a_bot() {
    let fixture = Fixture::new();
    let repo_key = "test-org/project";
    let repo = format!("repos/{repo_key}");
    let suffixes = [
        "/issues/5/labels/bug",
        "/issues/comments/123/reactions/+1",
        "/issues/comments/123/reactions",
        "/pulls/comments/456/reactions/1",
        "/issues/5",
        "/issues",
        "/issues/comments",
        "/issues/comments/",
        "/issues/7/comments",
        "/pulls/comments",
        "/pulls/7/comments",
        "/comments/123",
        "/pulls/7/reviews/123",
        "/pulls/7/comments/123",
        "/pulls/7",
    ];

    for bound in [false, true] {
        let repositories = if bound {
            json!({repo_key: "bot-agent"})
        } else {
            json!({})
        };
        crate::gh_shim::live_owners::decide_for_test(
            &fixture.paths.root,
            Some(&json!({
                "format_version": 1,
                "generation": 1,
                "repositories": repositories,
            })),
        );
        assert_eq!(
            list_in_force(&fixture.paths)
                .unwrap()
                .bindings
                .contains_key(repo_key),
            bound,
            "binding fixture setup"
        );

        for bypass in [None, Some("operator")] {
            let _env = Env::set("GH_SHIM_BYPASS", bypass);
            for suffix in suffixes {
                let endpoint = format!("{repo}{suffix}");
                let raw = vec!["api", "-X", "DELETE", endpoint.as_str()];
                assert!(judge(&argv(&raw)).is_none(), "module claimed {endpoint}");
                let _ = fs::remove_file(&fixture.paths.bypass_audit);
                let (status, forwarded, lines) = fixture.run(&raw);
                assert_eq!(
                    forwarded.is_none(),
                    bound || bypass.is_none(),
                    "{raw:?}: {lines:?}"
                );
                if bound {
                    // Unclassified write in a repository that has a bot.
                    assert_eq!(status, REFUSAL_EXIT_STATUS, "{raw:?}: {lines:?}");
                    assert_eq!(
                        lines,
                        [format!(
                            "gh-shim: gh_shim_unclassified: {}",
                            command_list::texts::undeclared(&argv(&raw))
                        )]
                    );
                    assert!(!fixture.paths.bypass_audit.exists());
                } else if bypass.is_some() {
                    // Today's fallback for an undeclared write with no bot:
                    // the operator's own gh runs, audited, without the shim's
                    // --hostname pin.
                    assert_eq!(status, 23, "{raw:?}: {lines:?}");
                    assert_eq!(lines, Vec::<String>::new());
                    let audit = read_bypass_audit(&fixture.paths).0.unwrap();
                    assert_eq!(audit.len(), 1);
                    assert_eq!(audit[0]["repository"], repo_key);
                } else {
                    assert_eq!(status, REFUSAL_EXIT_STATUS, "{raw:?}: {lines:?}");
                    assert!(
                        matches!(lines.as_slice(), [line] if line.starts_with("gh-shim: gh_shim_unbound_target:") && line.contains("GH_SHIM_BYPASS=operator")),
                        "{raw:?}: {lines:?}"
                    );
                    assert!(!fixture.paths.bypass_audit.exists());
                }
            }
        }
    }
}

#[test]
fn comment_reads_and_bot_edits_keep_their_own_routes() {
    let fixture = Fixture::new();
    let manifest = list_in_force(&fixture.paths).unwrap();
    for endpoint in [ISSUE_COMMENT, PULL_COMMENT] {
        assert!(
            matches!(
                classify(&argv(&["api", endpoint]), &manifest, "linux"),
                Classification::Mechanical
            ),
            "{endpoint} GET"
        );
    }
    match classify(
        &argv(&["api", "-X", "PATCH", ISSUE_COMMENT, "-f", "body=x"]),
        &manifest,
        "linux",
    ) {
        Classification::Governed { tuple, .. } => {
            assert_eq!(tuple, "api:PATCH:/repos/*/*/issues/comments/*")
        }
        other => panic!("own-comment PATCH changed route: {other:?}"),
    }

    // Non-DELETE methods keep their existing routes even with a flag our
    // strict reader doesn't know (`--jqish` on a governed review reply).
    assert!(judge(&argv(&[
        "api",
        "-X",
        "POST",
        "repos/cortexkit/aft/pulls/7/comments/99/replies",
        "-f",
        "body=Fixed",
        "--jqish",
    ]))
    .is_none());

    // A field-free read needs no bypass and still reaches upstream gh.
    let _env = Env::set("GH_SHIM_BYPASS", None);
    let (status, forwarded, lines) = fixture.run(&["api", ISSUE_COMMENT]);
    assert_eq!((status, lines), (23, Vec::new()));
    assert_eq!(
        forwarded,
        Some(vec!["api".to_string(), ISSUE_COMMENT.to_string()])
    );
    assert!(!fixture.paths.bypass_audit.exists());
}

#[test]
fn comment_deletion_rows_are_governed_and_checked_on_this_system() {
    let fixture = Fixture::new();
    let base = list_in_force(&fixture.paths).unwrap();
    for (endpoint, tuple) in [(ISSUE_COMMENT, ISSUE_TUPLE), (PULL_COMMENT, PULL_TUPLE)] {
        let args = argv(&["api", "-X", "DELETE", endpoint]);
        match classify(&args, &base, current_platform()) {
            Classification::Governed {
                tuple: found,
                canonical,
            } => {
                assert_eq!(found, tuple);
                assert_eq!(json!(canonical), json!(shape()));
            }
            other => panic!("{endpoint} should be governed bot speech: {other:?}"),
        }

        let mut older = base.clone();
        older.manifest_version = VERSION - 1;
        assert!(matches!(
            classify(&args, &older, "linux"),
            Classification::Unclassified
        ));

        let mut wrong_platform = base.clone();
        for rule in &mut wrong_platform.api_rules {
            if rule.method == "DELETE" && rule.path_glob.ends_with("/comments/*") {
                rule.platform = vec![];
            }
        }
        assert!(matches!(
            classify(&args, &wrong_platform, "linux"),
            Classification::Unclassified
        ));

        let mut missing = base.clone();
        missing
            .api_rules
            .retain(|rule| !(rule.method == "DELETE" && rule.path_glob.ends_with("/comments/*")));
        assert!(matches!(
            classify(&args, &missing, "linux"),
            Classification::Unclassified
        ));
    }

    // Dropping the row refuses the operator form too, even with the bypass.
    let _other = command_list::OtherVersionForTest::with(PULL_COMMENT_GLOB, None);
    fixture.refuses(
        &["api", "-X", "DELETE", PULL_COMMENT],
        "gh_shim_unclassified",
    );
}

#[test]
fn comment_deletion_refuses_bot_credentials_and_no_list() {
    let fixture = Fixture::new();
    {
        let _env = Env::set("GH_TOKEN", Some("fake-bot-token"));
        fixture.refuses(
            &["api", "-X", "DELETE", ISSUE_COMMENT],
            "gh_shim_bypass_bot_credentials",
        );
    }
    // No Service Connections decision means no list in force: never run as the person.
    fs::remove_file(
        fixture
            .paths
            .root
            .join(crate::gh_shim::live_owners::FILE_NAME),
    )
    .unwrap();
    crate::gh_shim::live_owners::forget_for_test(&fixture.paths.root);
    assert!(list_in_force(&fixture.paths).is_none());
    fixture.refuses(
        &["api", "-X", "DELETE", ISSUE_COMMENT],
        "gh_shim_manifest_unavailable",
    );
}

#[test]
fn bot_requests_carry_only_comment_id_and_pass_policy_replay() {
    use std::io::Cursor;

    let manifest = command_list::from_snapshot(&command_list::snapshot()).unwrap();
    let snapshot = command_list::snapshot();
    for (path, tuple) in [
        ("repos/Test-Org/unbound/issues/comments/123", ISSUE_TUPLE),
        ("repos/Test-Org/unbound/pulls/comments/123", PULL_TUPLE),
    ] {
        let slashed = format!("/{path}");
        for raw in [
            vec!["api", "-X", "DELETE", path],
            vec!["api", "--method=DELETE", slashed.as_str()],
            vec!["api", path, "-Xdelete"],
        ] {
            let args = argv(&raw);
            for platform in ["macos", "linux", "windows"] {
                assert!(
                    matches!(classify(&args, &manifest, platform), Classification::Governed { tuple: ref found, .. } if found == tuple),
                    "{raw:?} on {platform}"
                );
            }
            let request =
                canonicalize_governed_api(&args, tuple, &shape(), manifest.manifest_version)
                    .expect("strict delete canonicalizes");
            assert_eq!(request.action, tuple);
            assert_eq!(json!(request.target), json!({"comment_id": "123"}));
            assert!(request.body.is_empty());
            assert_eq!(request.repository.as_deref(), Some("test-org/unbound"));
            assert!(!request.edit_last);
            assert!(request.author_scope.is_none());

            let wire = governed_wire_request(
                &crate::gh_shim::v22_tests::rung(),
                "bot-agent",
                request.clone(),
            );
            assert_eq!(wire["target"], json!({"comment_id": "123"}));
            assert_eq!(wire["action"], tuple);
            assert!(wire.get("body").is_none(), "no body key on wire: {wire}");
            assert!(
                wire.get("author_scope").is_none(),
                "no author_scope: {wire}"
            );
            assert!(wire.get("edit_last").is_none());
            let invocation = request.invocation.clone().unwrap();
            assert!(
                validate_speech_policy(&snapshot, &snapshot, &wire, &invocation).is_ok(),
                "policy replay accepts its own request"
            );
            let mut changed = wire.clone();
            changed["target"]["comment_id"] = json!("124");
            assert!(
                validate_speech_policy(&snapshot, &snapshot, &changed, &invocation).is_err(),
                "changed comment id must fail policy replay"
            );
        }

        // Refused bot forms: payload, zero/non-digit id, output filter, wrong method/tuple.
        let rejected: Vec<Vec<&str>> = vec![
            vec!["api", "-X", "DELETE", path, "-f", "body=x"],
            vec!["api", "-X", "DELETE", path, "--input", "-"],
            vec!["api", "-X", "DELETE", path, "--jq", ".id"],
            vec!["api", "-X", "DELETE", path, "--silent"],
            vec!["api", "-X", "POST", path],
        ];
        for raw in rejected {
            let args = argv(&raw);
            let mut stdin = Cursor::new("");
            assert!(
                canonicalize_governed_api_from(
                    &args,
                    tuple,
                    &shape(),
                    manifest.manifest_version,
                    &mut stdin
                )
                .is_err(),
                "{raw:?} must not canonicalize as bot comment deletion"
            );
        }
        for bad_endpoint in [
            format!("{path}/extra"),
            path.replace("123", "0"),
            path.replace("123", "abc"),
            format!("{path}?x=1"),
        ] {
            let args = argv(&["api", "-X", "DELETE", &bad_endpoint]);
            let mut stdin = Cursor::new("");
            assert!(
                canonicalize_governed_api_from(
                    &args,
                    tuple,
                    &shape(),
                    manifest.manifest_version,
                    &mut stdin
                )
                .is_err(),
                "{bad_endpoint} must not canonicalize"
            );
        }
        // Mismatched tuple (pulls tuple with issues endpoint) refuses.
        let other_tuple = if tuple == ISSUE_TUPLE {
            PULL_TUPLE
        } else {
            ISSUE_TUPLE
        };
        let args = argv(&["api", "-X", "DELETE", path]);
        let mut stdin = Cursor::new("");
        assert!(canonicalize_governed_api_from(
            &args,
            other_tuple,
            &shape(),
            manifest.manifest_version,
            &mut stdin
        )
        .is_err());
    }
}

#[test]
fn completed_output_is_one_json_object_and_unknown_text_names_comment() {
    let request = json!({"action": ISSUE_TUPLE});
    let result = json!({"deleted": true, "comment": {"body": "paste this", "id": 123}});
    let out = confirmation(&result, &request).unwrap();
    assert!(out.ends_with('\n'));
    assert_eq!(out.lines().count(), 1);
    let parsed: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        parsed,
        json!({"deleted": true, "comment": result["comment"]})
    );
    assert!(confirmation(&result, &json!({"action": "issue comment"})).is_none());
    assert!(OUTCOME_UNKNOWN_TEXT.contains("nobody knows whether the comment is gone"));
}

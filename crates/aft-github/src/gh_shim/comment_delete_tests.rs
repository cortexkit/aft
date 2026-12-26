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
                matches!(classification, Classification::Admin { tuple: ref found } if found == tuple),
                "{platform} {endpoint}: {classification:?}"
            );
        }
    }
}

#[test]
fn harmful_comments_without_the_marker_say_the_way_out_first() {
    let fixture = Fixture::new();
    let _env = Env::set("GH_SHIM_BYPASS", None);
    for (raw, tuple) in [
        (vec!["api", "-X", "DELETE", ISSUE_COMMENT], ISSUE_TUPLE),
        (vec!["api", "-X", "DELETE", PULL_COMMENT], PULL_TUPLE),
        (
            vec!["api", "--method", "DELETE", ISSUE_COMMENT],
            ISSUE_TUPLE,
        ),
    ] {
        let (status, forwarded, lines) = fixture.run(&raw);
        assert_eq!((status, forwarded), (REFUSAL_EXIT_STATUS, None), "{raw:?}");
        assert_eq!(
            lines,
            [format!("gh-shim: This GitHub command is not a bot operation. If it should run as the operator, run it again with GH_SHIM_BYPASS=operator; the shim records that use. gh_shim_admin_tier: `{tuple}` runs under the operator's identity, not the bot's.")]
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
fn comment_deletion_needs_its_admin_rows_on_this_system() {
    let fixture = Fixture::new();
    let base = list_in_force(&fixture.paths).unwrap();
    for endpoint in [ISSUE_COMMENT, PULL_COMMENT] {
        let args = argv(&["api", "-X", "DELETE", endpoint]);

        let mut older = base.clone();
        older.manifest_version = VERSION - 1;
        assert!(matches!(
            classify(&args, &older, "linux"),
            Classification::Unclassified
        ));

        let mut wrong_platform = base.clone();
        for rule in &mut wrong_platform.api_rules {
            if rule.method == "DELETE" && rule.path_glob.ends_with("/comments/*") {
                rule.platform = vec!["linux".to_string()];
            }
        }
        assert!(matches!(
            classify(&args, &wrong_platform, "windows"),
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

        let mut wrong_tier = base.clone();
        for rule in &mut wrong_tier.api_rules {
            if rule.method == "DELETE" && rule.path_glob.ends_with("/comments/*") {
                rule.tier = Tier::Governed;
            }
        }
        assert!(matches!(
            classify(&args, &wrong_tier, "linux"),
            Classification::Unclassified
        ));
    }

    // Also on the live list: dropping the row refuses even with the bypass.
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

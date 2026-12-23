use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use tests::ScopedTestEnvVar as Env;

#[cfg(not(windows))]
const REPO: &str = "test-org/unbound";
const ENDPOINT: &str = "repos/test-org/unbound/actions/runs/42/approve";
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const MERGE: &str = "9876543210abcdef0123456789abcdef01234567";
const FIRST_PARENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE_TIP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const REPO_RUNNERS: &str = "repos/test-org/unbound/actions/runners?per_page=100&page=1";
const ORG_RUNNERS: &str = "orgs/test-org/actions/runners?per_page=100&page=1";
const ORG_GROUPS: &str =
    "orgs/test-org/actions/runner-groups?visible_to_repository=unbound&per_page=100&page=1";
#[cfg(not(windows))]
const MERGE_REF: &str = "refs/pull/42/merge";
const BASE_REPO: &str = "test-org/unbound";
const FORK_REPO: &str = "fork-owner/unbound";
const HOSTED: &str =
    "jobs:\n  smoke:\n    runs-on: ubuntu-latest\n  other:\n    runs-on: ['windows-2025']\n";
#[cfg(not(windows))]
const LOCAL_CALL: &str = "jobs: {unit: {uses: ./.github/workflows/unit.yml}}";

struct Replies {
    run: Value,
    commit: Value,
    api: BTreeMap<String, Result<Value, &'static str>>,
    workflows: BTreeMap<String, Result<&'static str, &'static str>>,
}

thread_local! {
    static REPLIES: RefCell<Option<Replies>> = const { RefCell::new(None) };
}

fn fake_get(args: &[String]) -> Result<String, String> {
    REPLIES.with_borrow(|slot| {
        let replies = slot.as_ref().unwrap();
        if args == ["repo", "view", "--json", "nameWithOwner,url"]
            || args == ["repo", "view", BASE_REPO, "--json", "nameWithOwner,url"]
        {
            if let Some(reply) = replies.api.get("repo view") {
                return reply.as_ref().map(Value::to_string).map_err(|error| error.to_string());
            }
            return Ok(json!({"nameWithOwner": BASE_REPO, "url": format!("https://github.com/{BASE_REPO}")}).to_string());
        }
        let endpoint = args[1].as_str();
        if let Some((dir, sha)) = endpoint.split_once("/contents/.github/workflows?ref=") {
            assert_eq!(args, ["api", endpoint, "--hostname", "github.com"]);
            if let Some(reply) = replies.api.get(endpoint) {
                return reply.as_ref().map(Value::to_string).map_err(|error| error.to_string());
            }
            let prefix = format!("{dir}/contents/.github/workflows/");
            let suffix = format!("?ref={sha}");
            let files: Vec<_> = replies.workflows.keys().filter_map(|path| {
                let name = path.strip_prefix(&prefix)?.strip_suffix(&suffix)?;
                Some(json!({"name": name, "path": format!(".github/workflows/{name}"), "type": "file"}))
            }).collect();
            return Ok(json!(files).to_string());
        }
        if endpoint.contains("/contents/") {
            assert_eq!(
                args,
                [
                    "api",
                    endpoint,
                    "--hostname",
                    "github.com",
                    "-H",
                    "Accept: application/vnd.github.raw+json",
                ]
            );
            return replies
                .workflows
                .get(endpoint)
                .unwrap_or_else(|| panic!("unexpected workflow read {endpoint}"))
                .map(str::to_owned)
                .map_err(str::to_owned);
        }
        assert_eq!(args, ["api", endpoint, "--hostname", "github.com"]);
        if let Some(reply) = replies.api.get(endpoint) {
            return reply.as_ref().map(Value::to_string).map_err(|error| error.to_string());
        }
        let value = match endpoint {
            "repos/test-org/unbound/actions/runs/42" => replies.run.clone(),
            "repos/test-org/unbound/pulls/42" => json!({
                "number": 42,
                "head": {"sha": HEAD, "repo": {"full_name": FORK_REPO, "owner": {"type": "User"}}},
                "base": {"sha": BASE_TIP, "repo": {"full_name": BASE_REPO, "owner": {"type": "Organization"}}},
            }),
            REPO_RUNNERS | ORG_RUNNERS => json!({"total_count": 0, "runners": []}),
            ORG_GROUPS => json!({"total_count": 0, "runner_groups": []}),
            _ if endpoint == format!("repos/{BASE_REPO}/commits/{MERGE}") => replies.commit.clone(),
            _ if endpoint == format!("repos/{BASE_REPO}/compare/{FIRST_PARENT}...{BASE_TIP}?per_page=1") =>
                json!({"status": "ahead", "base_commit": {"sha": FIRST_PARENT}, "merge_base_commit": {"sha": FIRST_PARENT}}),
            _ if endpoint == held_path(1) => json!({"total_count": 1, "workflow_runs": [{"id": 42}]}),
            _ => panic!("unexpected API read {endpoint}"),
        };
        Ok(value.to_string())
    })
}

fn held_path(page: u64) -> String {
    format!("repos/{BASE_REPO}/actions/runs?head_sha={HEAD}&status=action_required&per_page=100&page={page}")
}

fn replies(event: &str, status: &str, workflow: Result<&'static str, &'static str>) -> Replies {
    let mut replies = Replies {
        run: json!({
            "id": 42, "event": event, "status": status, "head_sha": HEAD,
            "path": ".github/workflows/ci.yml", "head_repository": { "full_name": FORK_REPO },
        }),
        commit: json!({"sha": MERGE, "parents": [{"sha": FIRST_PARENT}, {"sha": HEAD}]}),
        api: BTreeMap::new(),
        workflows: BTreeMap::new(),
    };
    replies.workflow(FORK_REPO, HEAD, "ci.yml", workflow);
    replies
}

impl Replies {
    fn workflow(
        &mut self,
        repository: &str,
        sha: &str,
        name: &str,
        source: Result<&'static str, &'static str>,
    ) {
        self.workflows.insert(
            format!("repos/{repository}/contents/.github/workflows/{name}?ref={sha}"),
            source,
        );
    }

    #[cfg(not(windows))]
    fn bind(&mut self, caller: &'static str, workflows: &[(&str, &'static str)]) {
        self.workflow(BASE_REPO, MERGE, "ci.yml", Ok(caller));
        self.run["referenced_workflows"] = workflows.iter().map(|(name, source)| {
            self.workflow(FORK_REPO, HEAD, name, Ok(source));
            self.workflow(BASE_REPO, MERGE, name, Ok(source));
            json!({"path": format!("{BASE_REPO}/.github/workflows/{name}@{MERGE}"), "sha": MERGE, "ref": MERGE_REF})
        }).collect();
    }
}

/// The shape GitHub returns today for a fork run held for approval.
// Only the non-Windows tests use it: Windows refuses fork-run approval
// before any read.
#[cfg(not(windows))]
fn completed_replies(conclusion: &str, workflow: Result<&'static str, &'static str>) -> Replies {
    let mut replies = replies("pull_request", "completed", workflow);
    replies.run["conclusion"] = json!(conclusion);
    replies
}

struct Fixture {
    paths: StatePaths,
    _env: Vec<Env>,
    _home: tempfile::TempDir,
    _guard: crate::test_env::GhShimStateGuard,
    _config: crate::gh_shim::user_config::fixture::OptIn,
}

impl Fixture {
    fn new(version: u64, declares_approval: bool) -> Self {
        let guard = crate::test_env::gh_shim_state_guard();
        let home = tempfile::tempdir().unwrap();
        let home_text = home.path().to_str().unwrap();
        let mut env = vec![Env::set("GH_SHIM_BYPASS", Some("operator"))];
        for key in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
            env.push(Env::set(key, Some(home_text)));
        }
        for key in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GH_HOST",
            "GH_CONFIG_DIR",
            "AFT_GH_SHIM_WORKER",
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
        let mut manifest = v23_tests::manifest();
        manifest.bindings.clear();
        manifest.manifest_version = version;
        if declares_approval {
            let additions: Value = serde_json::from_str(include_str!(
                "../../../aft/tests/fixtures/gh_shim/v30-additions.json"
            ))
            .unwrap();
            manifest.api_rules.extend(
                serde_json::from_value::<Vec<ApiRule>>(additions["api_rules"].clone()).unwrap(),
            );
        }
        tests::write_signed_manifest(&paths, manifest, unix_seconds());
        Self {
            paths,
            _env: env,
            _home: home,
            _guard: guard,
            _config: crate::gh_shim::user_config::fixture::OptIn::new(),
        }
    }

    fn run(
        &self,
        raw: &[&str],
        replies: Replies,
        delegate: impl FnMut(&[OsString]) -> i32,
    ) -> (i32, usize, Vec<String>) {
        self.run_args(
            &raw.iter().map(OsString::from).collect::<Vec<_>>(),
            replies,
            delegate,
        )
    }

    fn run_args(
        &self,
        args: &[OsString],
        replies: Replies,
        delegate: impl FnMut(&[OsString]) -> i32,
    ) -> (i32, usize, Vec<String>) {
        REPLIES.set(Some(replies));
        let (_guard, refusals) = capture_refusals_for_test();
        let (status, reads) = rename_guard::with_test_preflight_runner(fake_get, || {
            run_with(args, delegate, |_, _, _, _| Ok(None))
        });
        REPLIES.set(None);
        let lines = refusals.lock().unwrap().clone();
        (status, reads, lines)
    }

    fn refuses(&self, raw: &[&str], replies: Replies, expected_reads: usize, reason: &str) {
        self.refuses_native(raw, replies, expected_reads, reason);
        assert!(!self.paths.bypass_audit.exists());
    }

    fn refuses_native(&self, raw: &[&str], replies: Replies, expected_reads: usize, reason: &str) {
        let (status, reads, lines) = self.run(raw, replies, |_| {
            panic!("a refused invocation reached native gh: {raw:?}")
        });
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{raw:?}: {lines:?}");
        assert_eq!(reads, expected_reads, "{raw:?}: {lines:?}");
        assert!(
            matches!(lines.as_slice(), [line] if line.contains(reason)),
            "{lines:?}"
        );
    }
}

#[test]
fn endpoint_placeholders_are_refused_only_on_api_writes() {
    let fixture = Fixture::new(30, true);
    for placeholder in [
        "{owner}", "{repo}", "{branch}", ":owner", ":repo", ":branch",
    ] {
        let endpoint = format!("repos/test-org/unbound/actions/runs/42/{placeholder}");
        for raw in [
            ["api", "-iXPOST", &endpoint],
            ["api", placeholder, "--input=-"],
            ["api", "-o", &endpoint], // Unknown options do not prove this is a read.
        ] {
            fixture.refuses(
                &raw,
                replies("pull_request", "action_required", Ok(HOSTED)),
                0,
                "use a literal endpoint",
            );
        }
        let (status, reads, lines) = fixture.run(
            &["api", &endpoint],
            replies("pull_request", "action_required", Ok(HOSTED)),
            |_| 17,
        );
        assert_eq!((status, reads, lines), (17, 0, Vec::new()), "{endpoint}");
    }
}

#[test]
fn writes_refuse_url_components_in_gh_host_and_hostname() {
    let fixture = Fixture::new(30, true);
    for host in [
        "api.github.com/repos/test-org/unbound/actions/runs/42/approve#",
        "api.github.com/graphql#",
        "api.github.com?x",
        "api.github.com#x",
        "user@api.github.com",
        "api.github.com ",
        "api.github.com\t",
        "api.github.com:443",
        "",
    ] {
        let _host = Env::set("GH_HOST", Some(host));
        fixture.refuses(
            &["api", "user/repos", "--method=POST"],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "unset GH_HOST or set it to a bare hostname",
        );
    }
    for host in [
        "api.github.com/",
        "api.github.com?x",
        "api.github.com/graphql#",
        "user@api.github.com",
        "api.github.com ",
        "api.github.com\n",
    ] {
        let joined = format!("--hostname={host}");
        for raw in [
            vec!["api", "--hostname", host, "user/repos", "-Fname=value"],
            vec!["api", &joined, "user/repos", "-XPOST"],
            vec!["--hostname", host, "api", "user/repos", "-XPOST"],
        ] {
            fixture.refuses(
                &raw,
                replies("pull_request", "action_required", Ok(HOSTED)),
                0,
                "--hostname must be a bare hostname",
            );
        }
    }
    let _host = Env::set("GH_HOST", Some("GitHub.Example.COM"));
    let (status, reads, lines) = fixture.run(
        &["api", "--hostname=API.GITHUB.COM", "user/repos", "-XPOST"],
        replies("pull_request", "action_required", Ok(HOSTED)),
        |_| 17,
    );
    assert_eq!((status, reads, lines), (17, 0, Vec::new()));
}

#[test]
fn native_reads_require_a_bare_gh_host_without_bypass() {
    let fixture = Fixture::new(30, true);
    let _bypass = Env::set("GH_SHIM_BYPASS", None);
    let _host = Env::set("GH_HOST", Some("example.com/path"));
    for args in [&["repo", "view", "example/project"][..], &["api", "user"]] {
        fixture.refuses(
            args,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "unset GH_HOST or set it to a bare hostname",
        );
    }
}

#[test]
fn preflight_reads_require_a_bare_gh_host() {
    use std::time::{Duration, Instant};
    let _fixture = Fixture::new(30, true);
    let _host = Env::set("GH_HOST", Some("example.com/path"));
    let (result, reads) = rename_guard::with_test_preflight_runner(
        |_| Ok("{}".into()),
        || {
            rename_guard::read_preflight_gh(
                Path::new("unused"),
                &["repo".into(), "view".into()],
                Instant::now() + Duration::from_secs(2),
                1024,
            )
        },
    );
    assert_eq!(reads, 0);
    assert!(result
        .unwrap_err()
        .contains("unset GH_HOST or set it to a bare hostname"));
}

#[test]
fn noncanonical_graphql_endpoints_are_refused() {
    let fixture = Fixture::new(30, true);
    for endpoint in [
        "graphql.json",
        "api/GraphQL.json",
        "https://example.com/v3/GRAPHQL.json",
    ] {
        fixture.refuses_native(
            &["api", endpoint, "-f", "query={viewer{login}}"],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "GraphQL request refused",
        );
    }
}

#[test]
fn actions_runner_group_writes_on_numeric_organizations_are_refused_under_bypass() {
    let fixture = Fixture::new(30, true);
    let endpoint = "organizations/123/actions/runner-groups/4";
    fixture.refuses(
        &["api", "-XPATCH", endpoint, "-f", "name=fixture"],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "Actions runner and policy changes are not available through the shim",
    );
    assert_eq!(
        fixture.run(
            &["api", "-XGET", endpoint],
            replies("pull_request", "action_required", Ok(HOSTED)),
            |_| 17,
        ),
        (17, 0, Vec::new()),
    );
}

#[test]
fn actions_runner_and_policy_writes_are_refused_under_bypass() {
    let fixture = Fixture::new(30, true);
    for endpoint in [
        "orgs/example/actions/runner-groups",
        "repos/example/project/actions/permissions",
        "repos/example/project/actions/runners",
    ] {
        fixture.refuses(
            &["api", endpoint, "-XPOST"],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "Actions runner and policy changes are not available through the shim",
        );
        assert_eq!(
            fixture.run(
                &["api", endpoint],
                replies("pull_request", "action_required", Ok(HOSTED)),
                |_| 17,
            ),
            (17, 0, Vec::new()),
        );
    }
}

#[cfg(not(windows))]
#[test]
fn approval_ignores_schedule_only_self_hosted_workflows() {
    let fixture = Fixture::new(30, true);
    let caller = "on: pull_request\njobs: {unit: {uses: ./.github/workflows/unit.yml}}";
    let mut upstream = replies("pull_request", "action_required", Ok(caller));
    upstream.bind(
        caller,
        &[(
            "unit.yml",
            "on: workflow_call\njobs: {unit: {runs-on: ubuntu-latest}}",
        )],
    );
    for (repository, sha) in [(FORK_REPO, HEAD), (BASE_REPO, MERGE)] {
        upstream.workflow(
            repository,
            sha,
            "cost-gate.yml",
            Ok("on: {schedule: [{cron: '0 0 * * *'}]}\njobs: {cost: {runs-on: [self-hosted, mac-mini]}}"),
        );
    }
    let (status, reads, lines) = fixture.run(&["api", "-XPOST", ENDPOINT], upstream, |_| 17);
    assert_eq!((status, reads, lines), (17, 17, Vec::new()));
}

#[cfg(not(windows))]
#[test]
fn approval_checks_workflows_not_named_by_held_runs_at_each_revision() {
    let fixture = Fixture::new(30, true);
    for (repository, sha) in [(FORK_REPO, HEAD), (BASE_REPO, MERGE)] {
        let mut upstream = replies("pull_request", "action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        upstream.workflow(
            repository,
            sha,
            "review.yml",
            Ok("on: pull_request_review\njobs: {review: {runs-on: self-hosted}}"),
        );
        let (status, _, lines) = fixture.run(&["api", "-XPOST", ENDPOINT], upstream, |_| 0);
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{repository}: {lines:?}");
        assert!(lines[0].contains("workflow \"review.yml\""), "{lines:?}");
        assert!(!fixture.paths.bypass_audit.exists());
    }
}

#[cfg(not(windows))]
#[test]
fn approval_checks_extra_roots_with_mixed_or_uninspectable_triggers() {
    let fixture = Fixture::new(30, true);
    for source in [
        "on: [workflow_dispatch, issue_comment]\njobs: {unit: {runs-on: self-hosted}}",
        "on: {workflow_dispatch: {}, future_event: {}}\njobs: {unit: {runs-on: self-hosted}}",
        "on: {workflow_dispatch: invalid}\njobs: {unit: {runs-on: self-hosted}}",
        "on: []\njobs: {unit: {runs-on: self-hosted}}",
        "on: {workflow_dispatch: {}, <<: {pull_request: {}}}\njobs: {unit: {runs-on: self-hosted}}",
    ] {
        let mut upstream = replies("pull_request", "action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        upstream.workflow(BASE_REPO, MERGE, "extra.yml", Ok(source));
        let (status, _, lines) = fixture.run(&["api", "-XPOST", ENDPOINT], upstream, |_| 0);
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{source}: {lines:?}");
        assert!(
            lines[0].contains("workflow \"extra.yml\": job \"unit\" runs on \"self-hosted\""),
            "{lines:?}"
        );
        assert!(!fixture.paths.bypass_audit.exists());
    }
}

#[cfg(not(windows))]
#[test]
fn approval_refuses_an_unverifiable_workflow_directory() {
    let fixture = Fixture::new(30, true);
    let complete_entry =
        json!({"name": "ci.yml", "path": ".github/workflows/ci.yml", "type": "file"});
    for (listing, reason) in [
        (Err("permission denied"), "could not read"),
        (
            Ok(json!([complete_entry.clone(), complete_entry.clone()])),
            "cannot verify workflow directory entry",
        ),
        (
            Ok(json!([{"name": "ci.yml", "path": ".github/workflows/ci.yml", "type": "symlink"}])),
            "cannot verify workflow directory entry",
        ),
        (
            Ok(json!(vec![complete_entry; 1_000])),
            "listing may be incomplete",
        ),
        (Ok(json!([])), "a checked workflow is missing"),
    ] {
        let mut upstream = replies("pull_request", "action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        upstream.api.insert(
            format!("repos/{FORK_REPO}/contents/.github/workflows?ref={HEAD}"),
            listing,
        );
        fixture.refuses(&["api", "-XPOST", ENDPOINT], upstream, 9, reason);
    }
}

#[test]
fn undecodable_api_write_endpoints_refuse_before_native_dispatch() {
    let fixture = Fixture::new(30, true);
    for value in [
        "repos/test-org/unbound/actions/runs/42/%FF/../approve",
        "user/repos?value=%FF",
        "user/repos%gg",
        "user/repos%",
    ] {
        fixture.refuses(
            &["api", "-XPOST", value],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "use UTF-8 arguments and valid percent escapes",
        );
    }
}

#[test]
fn api_write_payload_percent_signs_are_literal() {
    let fixture = Fixture::new(30, true);
    let endpoint = "repos/o/r/issues/comments/123";
    for args in [
        ["api", "-XPATCH", endpoint, "-f", "body=100% complete"],
        ["api", "-XPATCH", endpoint, "--field", "body=%FF"],
        ["api", "-XPATCH", endpoint, "--input", "body%.json"],
        [
            "api",
            "-XPOST",
            "graphql",
            "-f",
            "query={ viewer { login } } # 100%",
        ],
    ] {
        let result = fixture.run(
            &args,
            replies("pull_request", "action_required", Ok(HOSTED)),
            |native| {
                assert_eq!(native, args);
                17
            },
        );
        assert_eq!(result, (17, 0, Vec::new()), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_api_write_arguments_refuse_before_native_dispatch() {
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new(30, true);
    let bad = OsString::from_vec(vec![0xff]);
    for args in [
        vec!["api".into(), "-XPOST".into(), bad.clone()],
        vec![
            "api".into(),
            "user/repos".into(),
            "--input".into(),
            bad.clone(),
        ],
        vec![bad, "api".into(), "user/repos".into(), "-XPOST".into()],
    ] {
        let (status, reads, lines) = fixture.run_args(
            &args,
            replies("pull_request", "action_required", Ok(HOSTED)),
            |_| panic!("native gh ran"),
        );
        assert_eq!((status, reads), (REFUSAL_EXIT_STATUS, 0));
        assert!(
            lines[0].contains("use UTF-8 arguments and valid percent escapes"),
            "{lines:?}"
        );
        assert!(!fixture.paths.bypass_audit.exists());
    }
}

#[test]
fn action_operation_suffixes_are_not_forwarded_unchecked() {
    let fixture = Fixture::new(30, true);
    fixture.refuses(
        &[
            "api",
            "-XPOST",
            "repos/test-org/unbound/actions/runs/42/approve.json",
        ],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "use gh api --method POST repos/OWNER/REPO/actions/runs/ID/approve",
    );
    fixture.refuses_native(
        &[
            "api",
            "-XPOST",
            "repos/test-org/unbound/actions/jobs/11/rerun.json",
        ],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "workflow rerun refused",
    );
}

#[test]
fn native_guard_rejects_even_canonical_approval_without_a_seal() {
    let (_guard, refusals) = capture_refusals_for_test();
    let args = [
        "api",
        "--method",
        "POST",
        ENDPOINT,
        "--hostname",
        "github.com",
    ]
    .map(OsString::from);
    assert_eq!(
        workflow_approval::guard_native(&args, |_| panic!("unsealed POST reached native gh")),
        REFUSAL_EXIT_STATUS
    );
    assert!(refusals.lock().unwrap()[0]
        .contains("the approval POST must pass the shim's workflow and runner checks"));
}

#[test]
fn operator_bypass_never_executes_aliases_or_extensions() {
    let fixture = Fixture::new(30, true);
    let config = fixture._home.path().join("gh");
    std::fs::create_dir(&config).unwrap();
    let file = config.join("config.yml");
    std::fs::write(
        &file,
        "version: 1\naliases:\n  ap: 'api -XPOST example'\n  'pr approval': 'api -XPOST example'\n",
    )
    .unwrap();
    for raw in [
        &["ap", "42"][..],
        &["--help", "ap"],
        &["third-party", "42"],
        &["extension", "exec", "third-party"],
        &["pr", "approval", "42"],
        &["pr", "--repo", "other/unbound", "approval", "42"],
    ] {
        fixture.refuses(
            raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "the shim only runs recognized built-in gh commands",
        );
    }
    for raw in [["alias", "list"], ["issue", "list"], ["extension", "list"]] {
        let (status, reads, lines) = fixture.run(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            |_| 17,
        );
        assert_eq!((status, reads, lines), (17, 0, Vec::new()), "{raw:?}");
    }
    for invalid in [
        "aliases: [",
        "aliases: *unresolved",
        "aliases: {}\naliases: {}\n",
    ] {
        std::fs::write(&file, invalid).unwrap();
        fixture.refuses(
            &["api", "-XPOST", "user/repos"],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "could not inspect gh's alias configuration",
        );
    }
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    fixture.refuses(
        &["api", "-XPOST", "user/repos"],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "could not inspect gh's alias configuration",
    );
}

#[test]
fn operator_bypass_refuses_changes_to_the_disposable_gh_config() {
    let fixture = Fixture::new(30, true);
    for args in [
        &["alias", "set", "hello", "status"][..],
        &["config", "set", "pager", "less"],
        &["config", "clear-cache"],
        &["auth", "login"],
        &["auth", "setup-git"],
    ] {
        fixture.refuses(
            args,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "gh configuration changes are not available through the shim with the operator bypass",
        );
    }
}

const LEADING_API_FLAGS: &[&[&str]] = &[
    &["-X", "POST"],
    &["-XPOST"],
    &["-X=POST"],
    &["--method", "POST"],
    &["--method=POST"],
    &["-f", "debug=true"],
    &["--raw-field=debug=true"],
    &["-F", "debug=true"],
    &["-H", "Accept: application/vnd.github+json"],
    &["--header=Accept: application/vnd.github+json"],
    &["--hostname", "github.com"],
    &["--config-dir", "config"],
    &["-R", BASE_REPO],
    &["--input", "body.json"],
    &["--jq", "."],
    &["--cache", "1h"],
    &["--silent"],
    &["-iXPOST"],
    &["--unknown-option", "value"],
];

#[test]
fn leading_options_cannot_hide_approval_or_rerun() {
    let fixture = Fixture::new(30, true);
    for leading in LEADING_API_FLAGS {
        let approve = with_api_endpoint(leading, ENDPOINT);
        fixture.refuses(
            &approve,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "use gh api --method POST repos/OWNER/REPO/actions/runs/ID/approve",
        );
    }
    for leading in LEADING_API_FLAGS {
        let rerun = with_api_endpoint(leading, "repos/test-org/unbound/actions/runs/42/rerun");
        assert_rerun_refused(&fixture, &rerun, "workflow rerun refused");
    }
}

fn with_api_endpoint<'a>(leading: &[&'a str], endpoint: &'a str) -> Vec<&'a str> {
    let mut args = [leading, &["api", endpoint]].concat();
    if !["-X", "--method", "-f", "--raw-field", "-F", "--input"]
        .iter()
        .any(|option| leading[0].starts_with(option))
    {
        args.extend(["--method", "POST"]);
    }
    args
}

fn assert_rerun_refused(fixture: &Fixture, raw: &[&str], reason: &str) {
    // Operator reruns reach their safety check after recording the attempt.
    fixture.refuses_native(
        raw,
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        reason,
    );
}

#[test]
fn repository_id_aliases_cannot_hide_approval_or_rerun() {
    let fixture = Fixture::new(30, true);
    let reason = "numeric /repositories/ID aliases are not accepted";
    for endpoint in [
        "/repositories/123/actions/runs/42/approve",
        "https://api.github.com/repositories/123/actions/runs/42/approve",
        "repositories/123/actions/runs/42/%61pprove?x=y",
    ] {
        for raw in [
            ["api", "-X", "POST", endpoint],
            ["-X", "POST", "api", endpoint],
        ] {
            fixture.refuses(
                &raw,
                replies("pull_request", "action_required", Ok(HOSTED)),
                0,
                reason,
            );
        }
    }
    for endpoint in [
        "/repositories/123/actions/runs/42/rerun",
        "repositories/123/actions/runs/42/rerun-failed-jobs",
        "https://api.github.com/repositories/123/actions/jobs/11/rerun",
    ] {
        assert_rerun_refused(&fixture, &["api", "-XPOST", endpoint], reason);
    }
}

#[test]
fn check_rerequest_endpoints_are_refused_before_bypass() {
    let fixture = Fixture::new(30, true);
    for endpoint in [
        "repos/test-org/unbound/check-suites/21/rerequest",
        "/repos/test-org/unbound/check-runs/12/rerequest",
        "/repositories/123/check-runs/12/rerequest",
        "https://api.github.com/repos/test-org/unbound/check-suites/21/%72erequest?x=y",
        "repos/test-org/unbound/check-suites/21/rerequest.json",
        "repos/test-org/unbound/check-runs/12/rerequest.json",
    ] {
        for raw in [
            ["api", "-X", "POST", endpoint],
            ["-X", "POST", "api", endpoint],
        ] {
            fixture.refuses(
                &raw,
                replies("pull_request", "action_required", Ok(HOSTED)),
                0,
                "check run and check suite rerequests are refused",
            );
        }
    }
}

#[test]
fn graphql_check_mutations_are_refused_before_native_dispatch() {
    let fixture = Fixture::new(30, true);
    for raw in [
        vec!["api", "graphql", "-f", "query=mutation { rerequestCheckSuite(input:{checkSuiteId:\"X\"}) { clientMutationId } }"],
        vec!["api", "/graphql", "--field=query=mutation { alias: rerequestCheckRun(input:{checkRunId:\"X\"}) { clientMutationId } }"],
        vec!["api", "-f", "query=mutation { ...Restart } fragment Restart on Mutation { rerunCheckSuite(input:{checkSuiteId:\"X\"}) { clientMutationId } }", "graphql"],
        vec!["api", "-H", "Accept: application/json", "-q", ".data", "graphql", "-f=query=mutation { rerunCheckRun(input:{checkRunId:\"X\"}) { clientMutationId } }"],
    ] {
        fixture.refuses_native(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "check run and check suite rerequests are refused",
        );
    }
}

#[test]
fn uninspectable_graphql_is_refused_before_native_dispatch() {
    let fixture = Fixture::new(30, true);
    for raw in [
        vec!["api", "graphql", "--input", "body.json"],
        vec!["api", "graphql", "--input=-"],
        vec!["api", "graphql", "-F", "query=@mutation.graphql"],
        vec!["api", "graphql", "-F=query=@-"],
        vec!["api", "graphql", "-Fquery={branch}"],
        vec!["api", "graphql", "-Fquery=:branch"],
        vec![
            "-X",
            "POST",
            "api",
            "graphql",
            "-f",
            "query=mutation { rerunCheckSuite { clientMutationId } }",
        ],
        vec![
            "api",
            "https://api.github.com/graphql",
            "-f",
            "query=mutation { rerunCheckSuite { clientMutationId } }",
        ],
        vec![
            "api",
            "HTTPS://api.github.com/graphql",
            "-f",
            "query=mutation { rerunCheckSuite { clientMutationId } }",
        ],
        vec![
            "api",
            "https://API.GITHUB.COM/graphql",
            "-f",
            "query=mutation { rerunCheckSuite { clientMutationId } }",
        ],
        vec![
            "api",
            "HtTpS://Api.GitHub.Com/graphql",
            "-f",
            "query=mutation { rerequestCheckSuite { clientMutationId } }",
        ],
        vec![
            "api",
            "graphql",
            "-f",
            "query={ viewer { login } }",
            "-f",
            "query[x]=ignored",
        ],
    ] {
        fixture.refuses_native(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "give inspectable inline query fields",
        );
    }
}

#[test]
fn checks_reads_and_unrelated_inline_graphql_keep_existing_policy() {
    let fixture = Fixture::new(30, true);
    for raw in [
        vec!["api", "repos/test-org/unbound/check-runs/12", "--jq", "graphql"],
        vec!["api", "graphql", "-f", "query={ viewer { login } }"],
        vec!["api", "graphql", "-f", "query=mutation { rerunCheckSuite: addStar(input:{starrableId:\"X\"}) { clientMutationId } }"],
    ] {
        let (status, reads, lines) = fixture.run(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            |args| {
                assert_eq!(args, raw.iter().map(OsString::from).collect::<Vec<_>>());
                17
            },
        );
        assert_eq!((status, reads, lines), (17, 0, Vec::new()), "{raw:?}");
    }
}

// Manifest version 30 declares fork-run approval for macOS and Linux only.
#[cfg(not(windows))]
#[test]
fn hosted_workflow_is_checked_at_the_fork_head_and_audited_before_post() {
    let fixture = Fixture::new(30, true);
    let events = [
        "pull_request",
        "pull_request_review",
        "pull_request_review_comment",
    ];
    for (index, event) in events.into_iter().enumerate() {
        let mut upstream = replies(event, "action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        let (status, reads, lines) =
            fixture.run(&["api", "--method", "POST", ENDPOINT], upstream, |args| {
                assert_eq!(
                    args,
                    [
                        "api",
                        "--method",
                        "POST",
                        ENDPOINT,
                        "--hostname",
                        "github.com"
                    ]
                );
                let (audit, error) = read_bypass_audit(&fixture.paths);
                assert_eq!(error, None);
                let audit = audit.unwrap();
                assert_eq!(audit.len(), index + 1);
                assert_eq!(audit[index]["repository"], REPO);
                assert_eq!(
                    audit[index]["tuple"],
                    "api:POST:/repos/*/*/actions/runs/*/approve"
                );
                0
            });
        assert_eq!((status, reads, lines), (0, 15, Vec::new()));
    }
}

#[cfg(not(windows))]
#[test]
fn unsafe_workflow_refuses_even_for_an_unbound_operator_bypass() {
    let fixture = Fixture::new(30, true);
    for (workflow, reason) in [
        (
            "jobs: {smoke: {runs-on: [ubuntu-latest, self-hosted]}}",
            "job \"smoke\" runs on \"self-hosted\"",
        ),
        (
            "jobs: {smoke: {runs-on: ubuntu-private}}",
            "job \"smoke\" uses unknown runner label \"ubuntu-private\"",
        ),
        (
            "jobs:\n  smoke:\n    runs-on: ${{ matrix.os }}\n",
            "job \"smoke\" uses an expression in runs-on",
        ),
        (
            "jobs: {smoke: {runs-on: {group: private, labels: ubuntu-latest}}}",
            "job \"smoke\" uses a runner group",
        ),
        (
            "jobs: {smoke: {uses: ./other.yml}}",
            "job \"smoke\" calls a reusable workflow",
        ),
        (
            "jobs: {smoke: {uses: owner/repo/.github/workflows/ci.yml@main}}",
            "job \"smoke\" calls a reusable workflow",
        ),
        (
            "jobs: {smoke: {uses: ./.github/workflows/%2Fci.yml}}",
            "job \"smoke\" calls a reusable workflow",
        ),
        (
            "jobs: {smoke: {runs-on: [}",
            "could not inspect the workflow YAML",
        ),
        (
            "jobs: {smoke: {runs-on: ubuntu-latest, Runs-On: self-hosted}}",
            "could not inspect the workflow YAML",
        ),
    ] {
        fixture.refuses(
            &["api", "--method", "POST", ENDPOINT],
            replies("pull_request", "action_required", Ok(workflow)),
            2,
            reason,
        );
    }
}

#[cfg(not(windows))]
#[test]
fn missing_workflow_wrong_event_and_wrong_status_refuse_before_post() {
    let fixture = Fixture::new(30, true);
    for (upstream, reads, reason) in [
        (
            replies("pull_request", "action_required", Err("404")),
            2,
            "at the run's head commit: workflow \"ci.yml\": could not fetch the workflow file",
        ),
        (
            replies("push", "action_required", Ok(HOSTED)),
            1,
            "run event \"push\" is not a fork pull request event",
        ),
        (
            replies("pull_request", "queued", Ok(HOSTED)),
            1,
            "run status \"queued\" is not \"action_required\"",
        ),
        (
            completed_replies("success", Ok(HOSTED)),
            1,
            "run status \"completed\" is not \"action_required\"",
        ),
    ] {
        fixture.refuses(
            &["api", "--method", "POST", ENDPOINT],
            upstream,
            reads,
            reason,
        );
    }
}

#[test]
fn older_or_undeclared_manifest_refuses_before_reads() {
    for (version, declares_approval) in [(29, false), (29, true), (30, false)] {
        Fixture::new(version, declares_approval).refuses(
            &["api", "--method", "POST", ENDPOINT],
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            &format!("is not declared in manifest {version}"),
        );
    }
}

#[test]
fn approval_cannot_override_the_checked_endpoint_or_host() {
    let fixture = Fixture::new(30, true);
    for raw in [
        vec![
            "api",
            "-XPOST",
            ENDPOINT,
            "--hostname",
            "enterprise.example",
        ],
        vec!["api", "-XPOST", ENDPOINT, "--input", "body.json"],
        vec![
            "api",
            "-XPOST",
            "repos/test-org/unbound/actions/runs/42/%61pprove?query=yes",
        ],
    ] {
        fixture.refuses(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "with an explicit repository and no other flags",
        );
    }
    fixture.refuses(
        &[
            "api",
            "-XPOST",
            "repos/{owner}/{repo}/actions/runs/42/approve",
        ],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "use a literal endpoint instead of repository or branch placeholders",
    );
}

#[cfg(not(windows))]
#[test]
fn approval_requires_the_operator_bypass_and_no_bot_credentials() {
    let fixture = Fixture::new(30, true);
    let raw = ["api", "-XPOST", ENDPOINT];
    {
        let _bypass = Env::set("GH_SHIM_BYPASS", None);
        fixture.refuses(
            &raw,
            replies("pull_request", "action_required", Ok(HOSTED)),
            0,
            "gh_shim_admin_tier",
        );
    }
    let _bot = Env::set("GH_TOKEN", Some("fake-bot-token"));
    fixture.refuses(
        &raw,
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "gh_shim_bypass_bot_credentials",
    );
}

#[cfg(windows)]
#[test]
fn windows_refuses_fork_run_approval_as_unclassified_before_preflight() {
    let fixture = Fixture::new(30, true);
    fixture.refuses(
        &["api", "-XPOST", ENDPOINT],
        replies("pull_request", "action_required", Ok(HOSTED)),
        0,
        "gh_shim_unclassified: api POST /repos/test-org/unbound/actions/runs/42/approve is not declared in manifest 30",
    );
}

// GitHub lists a held fork run as status "completed", conclusion
// "action_required" (seen on PR #1370's runs on 30 Nov 2026).
#[cfg(not(windows))]
#[test]
fn a_completed_run_held_for_approval_is_approved() {
    let fixture = Fixture::new(30, true);
    let mut upstream = completed_replies("action_required", Ok(LOCAL_CALL));
    upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
    let (status, reads, lines) =
        fixture.run(&["api", "--method", "POST", ENDPOINT], upstream, |_| 0);
    assert_eq!((status, reads, lines), (0, 15, Vec::new()));
}

#[cfg(not(windows))]
#[test]
fn nested_local_workflows_prove_matrix_and_literal_runner_labels() {
    let fixture = Fixture::new(30, true);
    let mut upstream = completed_replies("action_required", Ok(LOCAL_CALL));
    upstream.bind(
        LOCAL_CALL,
        &[
            (
                "unit.yml",
                "jobs: {suite: {uses: ./.github/workflows/suite.yaml}}",
            ),
            (
                "suite.yaml",
                "jobs:
  matrix-job:
    strategy:
      matrix:
        os: [ubuntu-24.04-arm, macos-26-intel]
        include: [{os: windows-11-arm}]
    runs-on: ${{ matrix.os }}
  windows-job:
    runs-on: ${{ inputs.windows_arm64_only && 'windows-11-arm' || 'windows-2025' }}
  literal-job:
    runs-on: ${{ 'ubuntu-latest' }}",
            ),
        ],
    );
    let (status, reads, lines) = fixture.run(&["api", "-XPOST", ENDPOINT], upstream, |_| 0);
    assert_eq!((status, reads, lines), (0, 17, Vec::new()));
}

#[cfg(not(windows))]
#[test]
fn local_workflow_runner_is_checked_in_both_the_fork_and_executed_revision() {
    let fixture = Fixture::new(30, true);
    for (repo, sha, reads, revision) in [
        (FORK_REPO, HEAD, 3, "head commit"),
        (BASE_REPO, MERGE, 8, "executed merge commit"),
    ] {
        let mut upstream = completed_replies("action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        upstream.workflow(
            repo,
            sha,
            "unit.yml",
            Ok("jobs: {unsafe: {runs-on: self-hosted}}"),
        );
        fixture.refuses(
            &["api", "-XPOST", ENDPOINT], upstream, reads,
            &format!("at the run's {revision}: workflow \"ci.yml\": local reusable workflow called by job \"unit\": workflow \"unit.yml\": job \"unsafe\" runs on \"self-hosted\""),
        );
    }
}

#[cfg(not(windows))]
#[test]
fn matrix_and_conditional_expressions_refuse_if_any_value_cannot_be_proven_hosted() {
    let fixture = Fixture::new(30, true);
    for (source, reason) in [
        ("jobs:\n  smoke:\n    runs-on: ${{ inputs.runner }}", "uses an expression in runs-on"),
        ("jobs:\n  smoke:\n    runs-on: ${{ fromJSON(needs.setup.outputs.runners) }}", "uses an expression in runs-on"),
        ("jobs:\n  smoke:\n    runs-on: ${{ inputs.pick && 'ubuntu-latest' || vars.runner }}", "uses an expression in runs-on"),
        ("jobs:\n  smoke:\n    runs-on: ${{ inputs.pick && 'ubuntu-latest' || 'self-hosted' }}", "runs on \"self-hosted\""),
        ("jobs:\n  smoke:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}", "uses an expression in runs-on"),
        ("jobs:\n  smoke:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        include: [{os: self-hosted}]", "runs on \"self-hosted\""),
        ("jobs:\n  smoke:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest, macos-private]", "uses unknown runner label \"macos-private\""),
    ] {
        fixture.refuses(
            &["api", "-XPOST", ENDPOINT],
            replies("pull_request", "action_required", Ok(source)), 2, &format!("job \"smoke\" {reason}"),
        );
    }
}

#[cfg(not(windows))]
#[test]
fn local_workflow_cycle_is_refused_before_reading_the_caller_again() {
    let fixture = Fixture::new(30, true);
    let mut upstream = replies("pull_request", "action_required", Ok(LOCAL_CALL));
    upstream.workflow(
        FORK_REPO,
        HEAD,
        "unit.yml",
        Ok("jobs: {loop: {uses: ./.github/workflows/ci.yml}}"),
    );
    fixture.refuses(
        &["api", "-XPOST", ENDPOINT],
        upstream,
        3,
        "job \"loop\": reusable workflow cycle through \"ci.yml\"",
    );
}

#[cfg(not(windows))]
#[test]
fn reusable_workflow_depth_is_bounded() {
    let fixture = Fixture::new(30, true);
    let mut upstream = replies("pull_request", "action_required", Ok(LOCAL_CALL));
    for (name, source) in [
        (
            "unit.yml",
            "jobs: {next: {uses: ./.github/workflows/two.yml}}",
        ),
        (
            "two.yml",
            "jobs: {next: {uses: ./.github/workflows/three.yml}}",
        ),
        (
            "three.yml",
            "jobs: {next: {uses: ./.github/workflows/four.yml}}",
        ),
        (
            "four.yml",
            "jobs: {too-deep: {uses: ./.github/workflows/five.yml}}",
        ),
    ] {
        upstream.workflow(FORK_REPO, HEAD, name, Ok(source));
    }
    fixture.refuses(
        &["api", "-XPOST", ENDPOINT],
        upstream,
        6,
        "job \"too-deep\": reusable workflow depth exceeds 4",
    );
}

#[cfg(not(windows))]
#[test]
fn unbound_executed_revision_never_falls_back_to_the_fork_head() {
    let fixture = Fixture::new(30, true);
    for (edit, reads, reason) in [
        (0, 3, "do not identify an immutable executed pull request merge commit"),
        (1, 3, "unbound reusable workflow"),
        (2, 4, "its second parent does not match the run's head SHA"),
        (3, 7, "job \"unit\": reusable workflow \"other.yml\" has no matching executed revision"),
        (4, 7, "at the run's executed merge commit: workflow \"ci.yml\": could not fetch the workflow file"),
        (5, 7, "a recorded reusable workflow is absent from the caller's local workflow graph"),
    ] {
        let mut upstream = completed_replies("action_required", Ok(LOCAL_CALL));
        upstream.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        match edit {
            0 => upstream.run.as_object_mut().unwrap().remove("referenced_workflows").map(drop).unwrap(),
            1 => upstream.run["referenced_workflows"][0]["sha"] = Value::Null,
            2 => upstream.commit["parents"][1]["sha"] = json!(MERGE),
            3 => upstream.workflow(BASE_REPO, MERGE, "ci.yml", Ok("jobs: {unit: {uses: ./.github/workflows/other.yml}}")),
            4 => upstream.workflow(BASE_REPO, MERGE, "ci.yml", Err("404")),
            5 => upstream.workflow(BASE_REPO, MERGE, "ci.yml", Ok(HOSTED)),
            _ => unreachable!(),
        }
        fixture.refuses(&["api", "-XPOST", ENDPOINT], upstream, reads, reason);
    }
}

#[cfg(not(windows))]
mod audit_regressions {
    use super::*;

    const APPROVE: &[&str] = &["api", "-XPOST", ENDPOINT];

    fn bound() -> Replies {
        let mut reply = completed_replies("action_required", Ok(LOCAL_CALL));
        reply.bind(LOCAL_CALL, &[("unit.yml", HOSTED)]);
        reply
    }

    #[test]
    fn inconsistent_recorded_workflow_revisions_refuse() {
        let fixture = Fixture::new(30, true);
        let caller = "jobs: {unit: {uses: ./.github/workflows/unit.yml}, other: {uses: ./.github/workflows/other.yml}}";
        for (case, reason) in [
            ("sha", "reusable workflows disagree on the revision"),
            ("ref", "reusable workflows disagree on the revision"),
            ("non-merge ref", "unbound reusable workflow"),
            ("path suffix", "unbound reusable workflow"),
            ("fork path", "unbound reusable workflow"),
        ] {
            let mut replies = completed_replies("action_required", Ok(caller));
            replies.bind(caller, &[("unit.yml", HOSTED), ("other.yml", HOSTED)]);
            let other = &mut replies.run["referenced_workflows"][1];
            match case {
                "sha" => {
                    other["sha"] = json!(FIRST_PARENT);
                    other["path"] = json!(format!(
                        "{BASE_REPO}/.github/workflows/other.yml@{FIRST_PARENT}"
                    ));
                }
                "ref" => other["ref"] = json!("refs/pull/43/merge"),
                "non-merge ref" => other["ref"] = json!("refs/heads/main"),
                "path suffix" => {
                    other["path"] = json!(format!(
                        "{BASE_REPO}/.github/workflows/other.yml@{FIRST_PARENT}"
                    ))
                }
                "fork path" => {
                    other["path"] =
                        json!(format!("{FORK_REPO}/.github/workflows/other.yml@{MERGE}"))
                }
                _ => unreachable!(),
            }
            fixture.refuses(APPROVE, replies, 4, reason);
        }
    }

    #[test]
    fn run_merge_and_pull_metadata_must_all_agree() {
        let fixture = Fixture::new(30, true);
        for (case, reads, reason) in [
            ("run id", 1, "returned run ID does not match run 42"),
            ("merge sha", 4, "different merge SHA"),
            ("one parent", 4, "exactly two parents"),
            ("three parents", 4, "exactly two parents"),
            ("PR not listed", 4, "run metadata does not list PR #42"),
            ("PR SHA", 5, "PR #42 does not match the run's head and base"),
            (
                "PR repo",
                5,
                "PR #42 does not match the run's head and base",
            ),
            (
                "PR base ancestry",
                6,
                "first parent is not on PR #42's base branch history",
            ),
        ] {
            let mut upstream = bound();
            match case {
                "run id" => upstream.run["id"] = json!(43),
                "merge sha" => upstream.commit["sha"] = json!(FIRST_PARENT),
                "one parent" => upstream.commit["parents"] = json!([{"sha": HEAD}]),
                "three parents" => {
                    upstream.commit["parents"] =
                        json!([{"sha": FIRST_PARENT}, {"sha": HEAD}, {"sha": BASE_TIP}])
                }
                "PR not listed" => upstream.run["pull_requests"] = json!([{"number": 43}]),
                "PR SHA" | "PR repo" => {
                    upstream.run["pull_requests"] = json!([]);
                    let (sha, repo) = if case == "PR SHA" {
                        (FIRST_PARENT, FORK_REPO)
                    } else {
                        (HEAD, BASE_REPO)
                    };
                    upstream.api.insert(format!("repos/{BASE_REPO}/pulls/42"), Ok(json!({
                        "number": 42,
                        "head": {"sha": sha, "repo": {"full_name": repo, "owner": {"type": "User"}}},
                        "base": {"sha": BASE_TIP, "repo": {"full_name": BASE_REPO, "owner": {"type": "Organization"}}},
                    })));
                }
                "PR base ancestry" => {
                    upstream.api.insert(format!("repos/{BASE_REPO}/compare/{FIRST_PARENT}...{BASE_TIP}?per_page=1"), Ok(json!({
                        "status": "diverged", "base_commit": {"sha": FIRST_PARENT}, "merge_base_commit": {"sha": HEAD},
                    })));
                }
                _ => unreachable!(),
            }
            fixture.refuses(APPROVE, upstream, reads, reason);
        }
    }

    #[test]
    fn empty_run_pr_associations_still_allow_approval_when_pr_read_binds_head() {
        let fixture = Fixture::new(30, true);
        let mut upstream = bound();
        upstream.run["pull_requests"] = json!([]);
        let (status, reads, lines) = fixture.run(APPROVE, upstream, |args| {
            assert_eq!(
                args,
                [
                    "api",
                    "--method",
                    "POST",
                    ENDPOINT,
                    "--hostname",
                    "github.com"
                ]
            );
            0
        });
        assert_eq!((status, reads, lines), (0, 15, Vec::new()));
    }

    #[test]
    fn merge_first_parent_at_pr_base_tip_needs_no_history_comparison() {
        let fixture = Fixture::new(30, true);
        let mut upstream = bound();
        upstream.commit["parents"][0]["sha"] = json!(BASE_TIP);
        let (status, reads, lines) = fixture.run(APPROVE, upstream, |args| {
            assert_eq!(
                args,
                [
                    "api",
                    "--method",
                    "POST",
                    ENDPOINT,
                    "--hostname",
                    "github.com"
                ]
            );
            0
        });
        assert_eq!((status, reads, lines), (0, 14, Vec::new()));
    }

    #[test]
    fn uninspectable_yaml_refuses_on_the_executed_merge_commit() {
        let fixture = Fixture::new(30, true);
        for (workflow, reason) in [
            ("jobs: {smoke: {runs-on: &label ubuntu-latest}}", "job \"smoke\" does not specify an inspectable runs-on"),
            ("name: &label ubuntu-latest\njobs: {smoke: {runs-on: *label}}", "job \"smoke\" does not specify an inspectable runs-on"),
            ("jobs: {smoke: {runs-on: !!str ubuntu-latest}}", "job \"smoke\" does not specify an inspectable runs-on"),
            ("jobs: {smoke: {<<: {runs-on: ubuntu-latest}}}", "job \"smoke\": could not inspect the workflow YAML"),
            ("jobs: {smoke: {runs-on: ubuntu-latest}}\n---\njobs: {}", "could not inspect the workflow YAML"),
            ("jobs: {smoke: {runs-on: {labels: ubuntu-latest, other: foo}}}", "job \"smoke\" does not specify an inspectable runs-on"),
            ("jobs: {smoke: {steps: []}}", "job \"smoke\" does not specify an inspectable runs-on"),
            ("jobs: {}", "could not inspect the workflow YAML"),
            ("jobs: {smoke: {uses: ./.github/workflows/other.yml, runs-on: ubuntu-latest}}", "job \"smoke\" declares both a reusable workflow and runs-on"),
            ("jobs:\n  smoke:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        include: [{other: ubuntu-latest}]", "job \"smoke\" uses an expression in runs-on"),
            ("jobs:\n  smoke:\n    runs-on: ${{ matrix.include }}\n    strategy:\n      matrix:\n        include: [ubuntu-latest]", "job \"smoke\" uses an expression in runs-on"),
            ("jobs: {smoke: {runs-on: macos-14}}", "job \"smoke\" uses unknown runner label \"macos-14\""),
        ] {
            let mut upstream = bound();
            upstream.workflow(BASE_REPO, MERGE, "unit.yml", Ok(workflow));
            fixture.refuses(APPROVE, upstream, 8, &format!(
                "at the run's executed merge commit: workflow \"ci.yml\": local reusable workflow called by job \"unit\": workflow \"unit.yml\": {reason}"
            ));
        }
    }

    #[test]
    fn another_held_run_cannot_escape_the_workflow_check() {
        let fixture = Fixture::new(30, true);
        let upstream = |source| {
            let mut reply = bound();
            let mut sibling = reply.run.clone();
            sibling["id"] = json!(43);
            sibling["path"] = json!(".github/workflows/other.yml");
            sibling["pull_requests"] = json!([{"number": 42}]);
            reply.api.insert(
                held_path(1),
                Ok(json!({"total_count": 2, "workflow_runs": [{"id": 42}, {"id": 43}]})),
            );
            reply
                .api
                .insert(format!("repos/{BASE_REPO}/actions/runs/43"), Ok(sibling));
            reply.workflow(FORK_REPO, HEAD, "other.yml", Ok(LOCAL_CALL));
            reply.workflow(BASE_REPO, MERGE, "other.yml", Ok(source));
            reply
        };
        fixture.refuses(APPROVE, upstream("jobs: {local: {runs-on: self-hosted}}"), 13,
            "at the run's executed merge commit: workflow \"other.yml\": job \"local\" runs on \"self-hosted\"");
        let mut bad_sibling = upstream(LOCAL_CALL);
        bad_sibling
            .api
            .get_mut(&format!("repos/{BASE_REPO}/actions/runs/43"))
            .unwrap()
            .as_mut()
            .unwrap()["head_sha"] = json!(FIRST_PARENT);
        fixture.refuses(
            APPROVE,
            bad_sibling,
            16,
            "held run 43: its head SHA does not match",
        );
        let (status, reads, lines) = fixture.run(APPROVE, upstream(LOCAL_CALL), |_| 0);
        assert_eq!((status, reads, lines), (0, 33, Vec::new()));
    }

    #[test]
    fn incomplete_held_listing_refuses_before_inventory() {
        let fixture = Fixture::new(30, true);
        for (count, ids, reason) in [
            (
                2,
                vec![json!({"id":42})],
                "incomplete or inconsistent workflow_runs listing",
            ),
            (
                1000,
                vec![json!({"id":42})],
                "incomplete or inconsistent workflow_runs listing",
            ),
            (
                1,
                vec![json!({"id":43})],
                "run 42 is missing from the held workflow run listing",
            ),
        ] {
            let mut reply = bound();
            reply.api.insert(
                held_path(1),
                Ok(json!({"total_count": count, "workflow_runs": ids})),
            );
            fixture.refuses(APPROVE, reply, 11, reason);
        }
    }

    fn runner(id: u64, labels: &[&str]) -> Value {
        let labels: Vec<_> = labels.iter().map(|name| json!({"name": name})).collect();
        json!({"id": id, "name": "registered-runner", "labels": labels, "status": "offline"})
    }

    #[test]
    fn repo_inventory_checks_later_pages_and_every_requested_label() {
        let fixture = Fixture::new(30, true);
        let upstream = |last_labels: &[&str]| {
            let mut reply = bound();
            let requested = "jobs: {smoke: {runs-on: [ubuntu-latest, macos-26]}}";
            reply.workflow(FORK_REPO, HEAD, "unit.yml", Ok(requested));
            reply.workflow(BASE_REPO, MERGE, "unit.yml", Ok(requested));
            let first_page: Vec<_> = (1..=100).map(|id| runner(id, &["ubuntu-latest"])).collect();
            reply.api.insert(
                REPO_RUNNERS.into(),
                Ok(json!({"total_count": 101, "runners": first_page})),
            );
            let page_two = REPO_RUNNERS.replace("&page=1", "&page=2");
            reply.api.insert(
                page_two,
                Ok(json!({"total_count": 101, "runners": [runner(101, last_labels)]})),
            );
            reply
        };
        fixture.refuses(APPROVE, upstream(&["UBUNTU-LATEST", "macos-26"]), 15,
            "run 42, workflow \"unit.yml\", job \"smoke\": self-hosted runner \"registered-runner\" has matching labels");
        let (status, reads, lines) = fixture.run(APPROVE, upstream(&["macos-26"]), |_| 0);
        assert_eq!((status, reads, lines), (0, 16, Vec::new()));
    }

    #[test]
    fn eligible_group_runner_is_checked_even_if_not_in_the_org_list() {
        let fixture = Fixture::new(30, true);
        let mut reply = bound();
        reply.api.insert(
            ORG_GROUPS.into(),
            Ok(json!({"total_count": 1, "runner_groups": [{"id": 9}]})),
        );
        reply.api.insert(
            "orgs/test-org/actions/runner-groups/9/runners?per_page=100&page=1".into(),
            Ok(json!({"total_count": 1, "runners": [runner(22, &["windows-2025"])]})),
        );
        fixture.refuses(
            APPROVE,
            reply,
            15,
            "job \"other\": self-hosted runner \"registered-runner\" has matching labels",
        );
    }

    #[test]
    fn unreadable_or_incomplete_inventory_refuses() {
        let fixture = Fixture::new(30, true);
        for (endpoint, reads, response) in [
            (REPO_RUNNERS, 12, Err("permission denied")),
            (
                REPO_RUNNERS,
                12,
                Ok(json!({"total_count": 2, "runners": [runner(1, &["unrelated"])]})),
            ),
            (ORG_GROUPS, 13, Err("permission denied")),
            (ORG_RUNNERS, 14, Err("permission denied")),
        ] {
            let mut reply = bound();
            reply.api.insert(endpoint.into(), response);
            fixture.refuses(
                APPROVE,
                reply,
                reads,
                if endpoint == ORG_GROUPS {
                    "could not read orgs/test-org/actions/runner-groups"
                } else {
                    "could not verify self-hosted runner inventory"
                },
            );
        }
    }

    #[test]
    fn fork_reruns_never_reach_the_native_delegate() {
        let fixture = Fixture::new(30, true);
        for (raw, expected_reads) in [
            (vec!["run", "rerun", "42", "--repo", BASE_REPO], 2),
            (vec!["run", "rerun", "--job", "11"], 3),
            (vec!["run", "--job", "11", "rerun"], 3),
            (
                vec![
                    "api",
                    "-XPOST",
                    "repos/test-org/unbound/actions/runs/42/rerun",
                ],
                2,
            ),
            (
                vec![
                    "api",
                    "repos/test-org/unbound/actions/runs/42/rerun-failed-jobs",
                    "-f",
                    "enable_debug_logging=true",
                ],
                2,
            ),
            (
                vec![
                    "api",
                    "-XPOST",
                    "repos/test-org/unbound/actions/jobs/11/rerun",
                ],
                3,
            ),
        ] {
            let mut reply = bound();
            reply.api.insert(
                format!("repos/{BASE_REPO}/actions/jobs/11"),
                Ok(json!({"id":11, "run_id":42})),
            );
            let (status, reads, lines) =
                fixture.run(&raw, reply, |_| panic!("a fork rerun was delegated"));
            assert_eq!(
                (status, reads),
                (REFUSAL_EXIT_STATUS, expected_reads),
                "{raw:?}: {lines:?}"
            );
            assert!(
                matches!(lines.as_slice(), [line] if line.contains("run 42 has a different head repository; fork workflow runs cannot be rerun")),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn same_repo_rerun_uses_the_checked_repository_and_preserves_flags() {
        let fixture = Fixture::new(30, true);
        let mut reply = bound();
        reply.run["head_repository"]["full_name"] = json!(BASE_REPO);
        let (status, reads, lines) = fixture.run(
            &["run", "rerun", "42", "--failed", "--debug"],
            reply,
            |args| {
                assert_eq!(
                    args,
                    [
                        "run",
                        "rerun",
                        "--repo",
                        "github.com/test-org/unbound",
                        "42",
                        "--failed",
                        "--debug"
                    ]
                );
                0
            },
        );
        assert_eq!((status, reads, lines), (0, 2, Vec::new()));
    }

    #[test]
    fn rerun_cannot_change_a_configured_enterprise_host_to_github_dot_com() {
        let fixture = Fixture::new(30, true);
        for raw in [
            vec!["run", "rerun", "42", "--repo", BASE_REPO],
            vec![
                "api",
                "-XPOST",
                "repos/test-org/unbound/actions/runs/42/rerun",
            ],
        ] {
            let mut reply = bound();
            reply.run["head_repository"]["full_name"] = json!(BASE_REPO);
            reply.api.insert(
                "repo view".into(),
                Ok(json!({
                    "nameWithOwner": BASE_REPO,
                    "url": format!("https://enterprise.example/{BASE_REPO}"),
                })),
            );
            let (status, reads, lines) = fixture.run(&raw, reply, |_| {
                panic!("a rerun was delegated to a different host")
            });
            assert_eq!((status, reads), (REFUSAL_EXIT_STATUS, 1));
            assert!(
                matches!(lines.as_slice(), [line] if line.contains("a verifiable github.com repository")),
                "{lines:?}"
            );
        }
    }
}

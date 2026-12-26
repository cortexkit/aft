use super::*;
use crate::gh_shim::tests::{connect_no_bot, ScopedTestEnvVar as Env};

const LIST: &str = "repos/Test-Org/unbound/security-advisories";
const REPORT: &str = "repos/Test-Org/unbound/security-advisories/GHSA-2345-cfgh-jmpq";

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
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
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
        connect_no_bot(&paths);
        Self {
            paths,
            _env: env,
            _home: home,
            _guard: guard,
            _config: crate::gh_shim::user_config::fixture::OptIn::new(),
        }
    }

    /// The status, what reached the real `gh`, and the refusals.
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

    fn refuses(&self, args: &[&str], reason: &str) {
        let (status, forwarded, lines) = self.run(args);
        assert_eq!(forwarded, None, "{args:?} reached gh");
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{args:?}");
        assert!(
            matches!(lines.as_slice(), [line] if line.contains(reason)),
            "{args:?}: {lines:?}"
        );
        assert!(!self.paths.bypass_audit.exists());
    }
}

fn argv(raw: &[&str]) -> Vec<OsString> {
    raw.iter().map(OsString::from).collect()
}

#[test]
fn security_reports_run_as_the_operator_and_leave_an_audit_line() {
    let fixture = Fixture::new();
    let slashed = format!("/{REPORT}");
    let filtered = format!("{LIST}?state=triage&per_page=100");
    let list = "api:GET:/repos/*/*/security-advisories";
    let read = "api:GET:/repos/*/*/security-advisories/*";
    let change = "api:PATCH:/repos/*/*/security-advisories/*";
    for (index, (raw, tuple)) in [
        (vec!["api", LIST], list),
        (
            vec!["api", "--paginate", &filtered, "--jq", ".[].ghsa_id"],
            list,
        ),
        (vec!["api", "-X", "GET", LIST, "-f", "state=draft"], list),
        (vec!["api", REPORT], read),
        (vec!["api", &slashed, "-q.state"], read),
        (
            vec!["api", "-X", "PATCH", REPORT, "-f", "state=closed"],
            change,
        ),
        (vec!["api", "-XPATCH", REPORT, "-fstate=closed"], change),
        (
            vec!["api", REPORT, "-F", "severity=low", "--method=PATCH"],
            change,
        ),
        (
            vec![
                "api",
                "--input",
                "-",
                "-H",
                "Accept: application/json",
                "--method",
                "patch",
                REPORT,
            ],
            change,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, forwarded, lines) = fixture.run(&raw);
        assert_eq!((status, lines), (23, Vec::new()), "{raw:?}");
        let mut expected: Vec<_> = raw.iter().map(|arg| arg.to_string()).collect();
        expected.extend(["--hostname", "github.com"].map(String::from));
        assert_eq!(forwarded, Some(expected));
        let records = read_bypass_audit(&fixture.paths).0.unwrap();
        assert_eq!(records.len(), index + 1);
        assert_eq!(records[index]["repository"], "test-org/unbound");
        assert_eq!(records[index]["tuple"], tuple);
    }
}

#[test]
fn security_reports_without_the_marker_say_the_way_out_first() {
    let fixture = Fixture::new();
    let _env = Env::set("GH_SHIM_BYPASS", None);
    for (raw, tuple) in [
        (vec!["api", LIST], "api:GET:/repos/*/*/security-advisories"),
        (
            vec!["api", REPORT],
            "api:GET:/repos/*/*/security-advisories/*",
        ),
        (
            vec!["api", "-XPATCH", REPORT, "-f", "state=closed"],
            "api:PATCH:/repos/*/*/security-advisories/*",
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
fn other_requests_on_security_reports_are_refused_with_the_marker_too() {
    let fixture = Fixture::new();
    let below = |rest: &str| format!("{REPORT}{rest}");
    let cve = below("/cve");
    let repo = "repos/test-org/unbound";
    for raw in [
        // Other methods, also the POST that a field or a body makes.
        vec!["api", "-X", "POST", &cve],
        vec!["api", "-XPATCH", &cve],
        vec!["api", &cve],
        vec!["api", "-X", "POST", LIST, "--input", "-"],
        vec!["api", LIST, "-f", "state=triage"],
        vec!["api", REPORT, "-Fseverity=low"],
        vec!["api", "-XPATCH", LIST, "-f", "state=closed"],
        vec!["api", "-X=PUT", REPORT],
        vec!["api", "--method=DELETE", REPORT],
        vec!["api", "-X", "PATCH", "-X", "GET", REPORT],
        vec!["api", "-iXDELETE", REPORT],
        // Another server, another login, a hidden method.
        vec!["api", REPORT, "--hostname", "example.com"],
        vec!["api", REPORT, "-H", "Authorization: token x"],
        vec!["api", REPORT, "-H", "X-HTTP-Method-Override: DELETE"],
        vec!["api", REPORT, "--unknown"],
        vec!["api", &format!("https://example.com/{REPORT}")],
        vec!["api", &format!("https://api.github.com/{REPORT}")],
        // Other spellings of the path.
        vec!["api", &format!("{repo}/pulls/../security-advisories")],
        vec!["api", &format!("{repo}/security%2Dadvisories")],
        vec!["api", &format!("{repo}%2Fsecurity-advisories")],
        vec!["api", &format!("{repo}/Security-Advisories")],
        vec!["api", &format!("{repo}//security-advisories")],
        vec!["api", &below("/")],
        vec!["api", &below("#x")],
        vec!["api", "-XPATCH", &below("?state=closed")],
        vec!["api", "repos/{owner}/{repo}/security-advisories"],
        vec!["api", "repos/:owner/:repo/security-advisories"],
        vec!["api", "repositories/123/security-advisories"],
        // Ids that GitHub doesn't give.
        vec!["api", &format!("{LIST}/123")],
        vec!["api", &format!("{LIST}/GHSA-2345-cfgh")],
        vec!["api", &format!("{LIST}/GHSA-2345-cfgh-jmpq-2345")],
        vec!["api", &format!("{LIST}/GHSA-2345-cfgh-abcd")],
        vec!["api", &format!("{LIST}/ghsa-2345-cfgh-jmpq")],
    ] {
        fixture.refuses(&raw, "gh_shim_unclassified");
    }
}

/// Only the endpoint counts: a folder of that name is an ordinary read, and a
/// public notice in GitHub's own collection is not a private report.
#[test]
fn reads_that_only_mention_security_reports_stay_reads() {
    let fixture = Fixture::new();
    for path in [
        "repos/test-org/unbound/contents/security-advisories/readme.md",
        "advisories/GHSA-2345-cfgh-jmpq",
    ] {
        assert!(judge(&argv(&["api", path])).is_none(), "{path}");
        assert!(matches!(
            super::super::classify(
                &argv(&["api", path]),
                &list_in_force(&fixture.paths).unwrap(),
                "linux"
            ),
            Classification::Mechanical
        ));
    }
}

#[test]
fn security_reports_need_a_shell_without_bot_credentials_or_a_worker() {
    let fixture = Fixture::new();
    {
        let _env = Env::set("GH_TOKEN", Some("fake-bot-token"));
        fixture.refuses(&["api", REPORT], "gh_shim_bypass_bot_credentials");
    }
    let _env = Env::set("AFT_GH_SHIM_WORKER", Some("1"));
    fixture.refuses(&["api", REPORT], "gh_shim_worker_native_gh");
}

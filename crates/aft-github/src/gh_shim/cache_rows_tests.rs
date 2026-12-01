use super::super::*;
use crate::gh_shim::tests::{write_signed_manifest, ScopedTestEnvVar as Env};

const LIST: &[&str] = &["cache", "list"];
const DELETE: &[&str] = &["cache", "delete", "123"];

fn manifest(version: u64, rows: &[(Tier, &str)]) -> Manifest {
    let mut manifest = v23_tests::manifest();
    manifest.manifest_version = version;
    manifest.bindings.clear();
    for (tier, tuple) in rows {
        manifest
            .tiers
            .entry(*tier)
            .or_default()
            .push(TupleDecl::Details {
                tuple: (*tuple).into(),
                platform: ["macos", "linux"].map(str::to_string).to_vec(),
                api_match: None,
                rationale: None,
            });
    }
    manifest
}

const ROWS: &[(Tier, &str)] = &[
    (Tier::Mechanical, "cache list"),
    (Tier::Admin, "cache delete"),
];

fn argv(raw: &[&str]) -> Vec<OsString> {
    raw.iter().map(OsString::from).collect()
}

#[test]
fn cache_rows_require_v32_and_the_correct_declared_tier() {
    for version in [32, 33] {
        let declared = manifest(version, ROWS);
        assert!(matches!(
            classify(&argv(LIST), &declared, "linux"),
            Classification::Mechanical
        ));
        assert!(matches!(
            classify(&argv(&["cache", "ls"]), &declared, "linux"),
            Classification::Mechanical
        ));
        assert!(matches!(
            classify(&argv(DELETE), &declared, "linux"),
            Classification::Admin { tuple } if tuple == "cache delete"
        ));
        for raw in [LIST, DELETE] {
            assert!(matches!(
                classify(&argv(raw), &declared, "windows"),
                Classification::Unclassified
            ));
        }
    }
    let wrong = [
        (Tier::Admin, "cache list"),
        (Tier::Mechanical, "cache delete"),
    ];
    for (version, rows) in [(31, ROWS), (32, &[][..]), (32, &wrong[..])] {
        let manifest = manifest(version, rows);
        for raw in [LIST, DELETE] {
            assert!(
                matches!(
                    classify(&argv(raw), &manifest, "linux"),
                    Classification::Unclassified
                ),
                "{raw:?} must be unclassified at v{version} with {rows:?}"
            );
        }
    }
}

struct Fixture {
    paths: StatePaths,
    _env: Vec<Env>,
    _home: tempfile::TempDir,
    _guard: crate::test_env::GhShimStateGuard,
    _config: crate::gh_shim::user_config::fixture::OptIn,
}

impl Fixture {
    fn new(version: u64, rows: &[(Tier, &str)]) -> Self {
        let guard = crate::test_env::gh_shim_state_guard();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap();
        let mut env = vec![
            Env::set("GH_REPO", Some("test-org/default")),
            Env::set("GH_HOST", Some("enterprise.example")),
            Env::set("AFT_GH_SPEECH_PROVISIONED", Some("1")),
        ];
        for key in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
            env.push(Env::set(key, Some(home_path)));
        }
        for key in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GH_CONFIG_DIR",
            "GH_SHIM_BYPASS",
            "AFT_GH_SHIM_WORKER",
            "AFT_GH_READ_SOCKET",
            "AFT_GH_READ_CAPABILITY_FILE",
            "AFT_GH_SHIM_TICKET",
            "AFT_GH_WORKER_WRITE_POLICY",
            "AFT_GH_SPEECH_START_VIEW",
        ] {
            env.push(Env::set(key, None));
        }
        let paths = StatePaths::from_process();
        let manifest = manifest(version, rows);
        manifest.validate().unwrap();
        write_signed_manifest(&paths, manifest, unix_seconds());
        Self {
            paths,
            _env: env,
            _home: home,
            _guard: guard,
            _config: crate::gh_shim::user_config::fixture::OptIn::new(),
        }
    }

    fn run(&self, raw: &[&str], delegate: impl FnMut(&[OsString]) -> i32) -> (i32, Vec<String>) {
        let (_capture, lines) = capture_refusals_for_test();
        let status = run_with(&argv(raw), delegate, |_, _, _, _| Ok(None));
        let lines = lines.lock().unwrap().clone();
        (status, lines)
    }

    fn refuses(&self, args: &[&str], code: RefusalCode, reason: &str) {
        let (status, lines) = self.run(args, |_| panic!("refused cache command reached gh"));
        assert_eq!(status, REFUSAL_EXIT_STATUS, "{args:?}: {lines:?}");
        assert!(
            matches!(lines.as_slice(), [line] if line.starts_with(&refusal_line(code, "")) && line.contains(reason)),
            "{args:?}: {lines:?}"
        );
        assert!(!self.paths.bypass_audit.exists());
    }
}

#[test]
fn cache_rows_refuse_until_declared_even_with_operator_bypass() {
    for (version, rows) in [(31, ROWS), (32, &[][..])] {
        let fixture = Fixture::new(version, rows);
        let _bypass = Env::set("GH_SHIM_BYPASS", Some("operator"));
        for raw in [LIST, DELETE] {
            fixture.refuses(
                raw,
                RefusalCode::Unclassified,
                "needs a manifest declaration",
            );
        }
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cache_list_forwards_reviewed_flags_without_operator_bypass_or_audit() {
    let fixture = Fixture::new(32, ROWS);
    let raw = [
        "cache",
        "list",
        "--repo=github.com/Test-Org/Explicit",
        "-L25",
        "--key",
        "build-",
        "-r",
        "refs/heads/main",
        "-S",
        "size_in_bytes",
        "-O=asc",
        "--json",
        "id,key",
        "-q",
        ".[].key",
        "--template={{.}}",
    ];
    assert_eq!(
        fixture.run(&raw, |forwarded| {
            assert_eq!(
                forwarded,
                [
                    "cache",
                    "list",
                    "--repo",
                    "github.com/test-org/explicit",
                    "-L25",
                    "--key",
                    "build-",
                    "-r",
                    "refs/heads/main",
                    "-S",
                    "size_in_bytes",
                    "-O=asc",
                    "--json",
                    "id,key",
                    "-q",
                    ".[].key",
                    "--template={{.}}",
                ]
            );
            23
        }),
        (23, Vec::new())
    );
    assert!(!fixture.paths.bypass_audit.exists());
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cache_delete_requires_operator_and_audits_before_delegating() {
    let fixture = Fixture::new(32, ROWS);
    fixture.refuses(
        DELETE,
        RefusalCode::AdminTier,
        &admin_tier_refusal_text("cache delete"),
    );
    let _bypass = Env::set("GH_SHIM_BYPASS", Some("operator"));
    for (args, reviewed, repository) in [
        (DELETE, &["123"][..], "test-org/default"),
        (
            &["cache", "delete", "linux-build", "-RTest-Org/Explicit"][..],
            &["linux-build"][..],
            "test-org/explicit",
        ),
        (
            &[
                "cache",
                "delete",
                "-a",
                "--ref=refs/heads/main",
                "--succeed-on-no-caches",
            ][..],
            &["-a", "--ref=refs/heads/main", "--succeed-on-no-caches"][..],
            "test-org/default",
        ),
    ] {
        assert_eq!(
            fixture.run(args, |forwarded| {
                let pinned_repo = format!("github.com/{repository}");
                let mut expected = vec!["cache", "delete", "--repo", &pinned_repo];
                expected.extend_from_slice(reviewed);
                assert_eq!(forwarded, expected);
                let (audit, error) = read_bypass_audit(&fixture.paths);
                assert!(error.is_none(), "{error:?}");
                let record = audit.unwrap().pop().unwrap();
                assert_eq!(record["tuple"], "cache delete");
                assert_eq!(record["repository"], repository);
                assert!(record["as_of_unix_secs"].as_u64().unwrap() > 0);
                23
            }),
            (23, Vec::new())
        );
    }
    let (audit, error) = read_bypass_audit(&fixture.paths);
    assert!(error.is_none(), "{error:?}");
    assert_eq!(audit.unwrap().len(), 3);
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cache_rows_refuse_unreviewed_flags_and_shapes() {
    let fixture = Fixture::new(32, ROWS);
    let _bypass = Env::set("GH_SHIM_BYPASS", Some("operator"));
    for raw in [
        &["cache", "list", "--hostname=example.com"][..],
        &["cache", "list", "--limit", "--debug"][..],
        &["cache", "list", "--all"][..],
        &["cache", "list", "extra-positional"][..],
        &["cache", "delete", "123", "--force"][..],
        &["cache", "delete", "123", "-ax"][..],
        &["cache", "delete", "--ref", "--all"][..],
        &["cache", "delete", "123", "456"][..],
        &["cache", "delete", "123", "--all"][..],
        &["cache", "delete"][..],
    ] {
        fixture.refuses(raw, RefusalCode::UnsupportedFlag, "");
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cache_rows_refuse_worker_native_access_even_with_operator_bypass() {
    let fixture = Fixture::new(32, ROWS);
    let _worker = Env::set("AFT_GH_SHIM_WORKER", Some("1"));
    let _bypass = Env::set("GH_SHIM_BYPASS", Some("operator"));
    for raw in [LIST, DELETE] {
        fixture.refuses(
            raw,
            RefusalCode::WorkerNativeGh,
            native_guard::WORKER_MARKED_REFUSAL,
        );
    }
}

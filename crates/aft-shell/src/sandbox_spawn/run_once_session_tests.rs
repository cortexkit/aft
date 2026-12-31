use super::*;
use crate::bash_background::scope_start::SESSION_KEYS;
use crate::bash_permissions::host_lane_analyzer::Analysis;

const FIXTURE: &str = "AFT_TEST_RUN_ONCE_SESSION";
const SHELL: &str = "/bin/sh";
const SCRIPT: &str =
    r#"printf '%s\n' "${XDG_RUNTIME_DIR-unset}" "${DBUS_SESSION_BUS_ADDRESS-unset}""#;

#[test]
fn linux_run_once_session_launch() {
    if let Ok(case) = std::env::var(FIXTURE) {
        check_launches(&case);
        return;
    }

    // Let each fixture supply the daemon environment without writing to the
    // process-wide environment shared by the other tests.
    let storage = tempfile::tempdir().unwrap();
    for (case, runtime, bus) in [
        (
            "both",
            Some("/fixture/runtime"),
            Some("unix:path=/fixture/bus"),
        ),
        ("runtime", Some("/fixture/runtime"), None),
        ("absent", None, None),
    ] {
        let mut process = Command::new(std::env::current_exe().unwrap());
        process
            .arg("--exact")
            .arg(concat!(
                "sandbox_spawn::escape_grant_tests::run_once_session_tests::",
                "linux_run_once_session_launch"
            ))
            .env_clear()
            .env("AFT_STORAGE_DIR", storage.path().join(case))
            .env(FIXTURE, case);
        for (name, value) in SESSION_KEYS.into_iter().zip([runtime, bus]) {
            if let Some(value) = value {
                process.env(name, value);
            }
        }
        let result = process.output().unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{case}: {stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

fn check_launches(case: &str) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let ctx = SandboxFixture::strict(root.into());
    let principal = AuthenticatedPrincipal::FirstParty;
    let expected = match case {
        "both" => "/fixture/runtime\nunix:path=/fixture/bus\n",
        "runtime" => "/fixture/runtime\nunset\n",
        "absent" => "unset\nunset\n",
        _ => panic!("unknown fixture {case}"),
    };
    let overrides = HashMap::from([
        (SESSION_KEYS[0].into(), "/caller/runtime".into()),
        (SESSION_KEYS[1].into(), "unix:path=/caller/bus".into()),
    ]);
    let with_overrides = "/caller/runtime\nunix:path=/caller/bus\n";

    let mut profile = SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        root.into(),
    )
    .unwrap();
    profile.mode = SandboxMode::Strict;
    let sandboxed = SpawnPlan::Launcher {
        profile,
        launcher_path: SHELL.into(),
        task_launcher: None,
        test_trust_anchor: None,
    };
    assert_eq!(print_session(&sandboxed, &HashMap::new()), "unset\nunset\n");
    assert_eq!(print_session(&sandboxed, &overrides), with_overrides);

    let mint = |input: &HashMap<String, String>, saved: bool, worker: bool| {
        let environment = approved_payload_environment(input, root);
        let payload =
            sandbox_escape::EscapePayload::prepare(root, "run-once", &environment).unwrap();
        let shell = Path::new(SHELL);
        let mut grant = with_worker_jail(worker, || {
            if saved {
                payload.prepare_list_match(
                    &principal,
                    SCRIPT.as_bytes(),
                    root,
                    root,
                    shell,
                    Analysis {
                        programs: Default::default(),
                        pin_prefix: String::new(),
                    },
                )
            } else {
                payload.prepare_card(&principal, SCRIPT.as_bytes(), root, root, shell, None)
            }
        })
        .unwrap();
        let grant_id = grant.bind(&ctx).unwrap();
        let snapshot =
            ProviderApprovalSnapshot::new(input.clone(), environment.clone(), None, None);
        let snapshot = if saved {
            snapshot
        } else {
            snapshot.with_daemon_session()
        };
        save_provider_approval(&ctx, &grant_id, snapshot);
        HostEscalationAttempt {
            grant_id,
            command: SCRIPT.as_bytes().into(),
            root: root.into(),
            cwd: root.into(),
            shell_path: shell.into(),
            environment,
        }
    };

    let resolve = |attempt: &HostEscalationAttempt| {
        resolve_sandbox_spawn_with_mode(
            &ctx,
            &principal,
            RequestedSandboxTier::Host,
            SandboxTaskKind::BashForeground,
            root,
            Some(attempt),
            SandboxMode::Strict,
            None,
        )
    };
    let check = |attempt: &HostEscalationAttempt, output: &str| {
        let plan = resolve(attempt);
        assert!(matches!(plan.policy(), SpawnPlan::Host { .. }), "{plan:?}");
        assert_eq!(print_session(&plan, &overrides), output);
    };

    let before_approval = mint(&HashMap::new(), false, true);
    assert!(matches!(
        resolve(&before_approval),
        SpawnPlan::Refused { .. }
    ));
    sandbox_escape::approve_run_once_grant(&ctx, &before_approval.grant_id);
    check(&before_approval, expected);

    let run_once = mint(&overrides, false, false);
    sandbox_escape::approve_run_once_grant(&ctx, &run_once.grant_id);
    check(&run_once, expected);

    let mut changed = mint(&overrides, false, false);
    sandbox_escape::approve_run_once_grant(&ctx, &changed.grant_id);
    changed.environment.remove(OsStr::new(SESSION_KEYS[0]));
    assert!(matches!(
        resolve(&changed),
        SpawnPlan::Refused {
            mismatch_class: Some("digest_mismatch"),
            ..
        }
    ));

    // A non-worker host grant may be usable with no explicit choice. An Always
    // answer also allows its current call, but does not approve session data.
    check(&mint(&HashMap::new(), false, false), "unset\nunset\n");
    let always = mint(&overrides, false, false);
    sandbox_escape::approve_worker_grant(&ctx, &always.grant_id);
    check(&always, with_overrides);
    check(&mint(&HashMap::new(), true, false), "unset\nunset\n");
}

fn print_session(plan: &SpawnPlan, overrides: &HashMap<String, String>) -> String {
    let mut command = Command::new(SHELL);
    command.args(["-c", SCRIPT]);
    apply_sandbox_environment(plan, &mut command, overrides);
    let output = command.output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

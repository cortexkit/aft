use super::policy_fixture::SandboxFixture;
use super::*;

#[path = "list_launch_tests.rs"]
mod list_launch_tests;
#[cfg(target_os = "linux")]
#[path = "run_once_session_tests.rs"]
mod run_once_session_tests;

#[test]
fn sandbox_escape_grant_outlives_the_ordinary_host_prompt_window() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("project");
    let storage = fixture.path().join("storage");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.clone());
    config.storage_dir = Some(storage.clone());
    let ctx = SandboxFixture::new(config);
    let principal = AuthenticatedPrincipal::FirstParty;
    let environment = approved_payload_environment(&HashMap::new(), &fixture.path().join("tmp"));
    let id = mint_host_escalation_grant(
        &ctx,
        &principal,
        b"pwd",
        &root,
        &root,
        Path::new("/bin/sh"),
        &environment,
        &storage,
        "escape-ttl",
    )
    .unwrap();
    super::sandbox_escape::retain_host_escalation_for_escape(&ctx, &id).unwrap();
    let store = ctx.escalation_grants().inner_lock();
    let expires = store.grants[&id].expires_at;
    assert!(expires > Instant::now() + ESCALATION_GRANT_TTL);
    assert!(
        expires >= Instant::now() + Duration::from_millis(super::sandbox_escape::EXPIRES_IN_MS)
    );
}

#[test]
fn sandbox_escape_worker_grant_is_unusable_until_approved_and_cannot_replay() {
    check_worker_escape_grant(false);
}

#[test]
fn sandbox_escape_worker_minted_grant_requires_approval_for_unjailed_spenders() {
    check_worker_escape_grant(true);
}

fn check_worker_escape_grant(mint_as_worker: bool) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let ctx = SandboxFixture::new(crate::config::Config::default());
    let principal = AuthenticatedPrincipal::FirstParty;
    let environment = approved_payload_environment(&HashMap::new(), &root.join("tmp"));
    let id = with_worker_jail(mint_as_worker, || {
        mint_host_escalation_grant(
            &ctx,
            &principal,
            b"pwd",
            root,
            root,
            Path::new("/bin/sh"),
            &environment,
            root,
            "worker-escape",
        )
    })
    .unwrap();
    sandbox_escape::retain_host_escalation_for_escape(&ctx, &id).unwrap();
    let attempt = HostEscalationAttempt {
        grant_id: id.clone(),
        command: b"pwd".to_vec(),
        root: root.into(),
        cwd: root.into(),
        shell_path: Path::new("/bin/sh").into(),
        environment,
    };
    let consume = || consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now());
    if mint_as_worker {
        assert!(matches!(consume(), Err(EscalationRefusal::WrongPrincipal)));
    }
    with_worker_jail(true, || {
        assert!(matches!(consume(), Err(EscalationRefusal::WrongPrincipal)));
        sandbox_escape::approve_worker_grant(&ctx, &id);
        assert!(consume().is_ok());
        assert!(matches!(consume(), Err(EscalationRefusal::Consumed)));
    });
}

#[test]
fn sandbox_escape_card_binds_task_environment_and_exact_pin_prefix() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::analyze;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ctx = SandboxFixture::new(crate::config::Config::default());
    let principal = AuthenticatedPrincipal::FirstParty;
    let shell = Path::new("/bin/bash").canonicalize().unwrap();
    let command = "id";
    let mut environment = approved_payload_environment(&HashMap::new(), &root);
    environment.insert("PATH".into(), "/bin:/usr/bin".into());
    environment.retain(|name, _| !name.to_string_lossy().starts_with("LC_") && name != "LANG");
    let analyze_card = |env: &ChildEnvironment| {
        analyze(command, BashShell::Bash, &shell, &root, env, |_, _| Ok(())).unwrap()
    };
    let mut analyzed_env = None;
    let mut prefix = String::new();
    let grant = sandbox_escape::mint_host_escape_card(
        &ctx,
        &principal,
        command.as_bytes(),
        &root,
        &root,
        &shell,
        &environment,
        &root,
        "pin-card",
        |env| {
            let analysis = analyze_card(env);
            prefix.clone_from(&analysis.pin_prefix);
            analyzed_env = Some(env.clone());
            Some((Ok(analysis), Default::default()))
        },
    )
    .unwrap();
    let mut attempt = HostEscalationAttempt {
        grant_id: grant,
        command: command.as_bytes().to_vec(),
        root: root.clone(),
        cwd: root.clone(),
        shell_path: shell.clone(),
        environment: environment.clone(),
    };
    let prepared =
        consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()).unwrap();
    assert_eq!(prepared.0.environment, analyzed_env.unwrap());
    assert!(prefix.contains("builtin hash -p"));
    assert_eq!(
        prepared.command_text().unwrap(),
        format!("{prefix}{command}")
    );

    attempt.grant_id = sandbox_escape::mint_host_escape_card(
        &ctx,
        &principal,
        command.as_bytes(),
        &root,
        &root,
        &shell,
        &environment,
        &root,
        "pin-card",
        |env| Some((Ok(analyze_card(env)), Default::default())),
    )
    .unwrap();
    let (session, task) = {
        let store = ctx.escalation_grants().inner_lock();
        let grant = &store.grants[&attempt.grant_id];
        (grant.session_dir.clone(), grant.task_id.clone())
    };
    let task =
        crate::bash_background::persistence::resolve_uninitialized_task_layout(&session, &task)
            .unwrap();
    let mut file = crate::bash_background::persistence::open_control_file(
        &task,
        crate::bash_background::persistence::COMMAND_FILE,
    )
    .unwrap();
    let before = read_held_payload(&mut file).unwrap();
    assert_eq!(before, format!("{prefix}{command}").as_bytes());
    // Alter the pin without touching any user bytes or the existing manifest.
    let command_file = task
        .paths
        .control_dir
        .join(crate::bash_background::persistence::COMMAND_FILE);
    std::fs::write(command_file, format!("#{prefix}{command}")).unwrap();
    assert!(matches!(
        consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()),
        Err(EscalationRefusal::DigestMismatch)
    ));
}

#[test]
fn sandbox_escape_non_bash_card_runs_original_bytes_without_pins() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{analyze, NotProvable};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let shell = root.join("sh");
    std::fs::copy("/bin/sh", &shell).unwrap();
    let ctx = SandboxFixture::new(crate::config::Config::default());
    let principal = AuthenticatedPrincipal::FirstParty;
    let command = "/bin/pwd";
    let environment = approved_payload_environment(&HashMap::new(), &root);
    let id = sandbox_escape::mint_host_escape_card(
        &ctx,
        &principal,
        command.as_bytes(),
        &root,
        &root,
        &shell,
        &environment,
        &root,
        "non-bash-card",
        |env| {
            assert_eq!(
                analyze(command, BashShell::Bash, &shell, &root, env, |_, _| Ok(())),
                Err(NotProvable::LaunchShell)
            );
            None
        },
    )
    .unwrap();
    assert!(sandbox_escape::draft_program_offer(&ctx, &id).is_none());
    sandbox_escape::approve_worker_grant(&ctx, &id);
    let attempt = HostEscalationAttempt {
        grant_id: id,
        command: command.as_bytes().to_vec(),
        root: root.clone(),
        cwd: root.clone(),
        shell_path: shell.clone(),
        environment,
    };
    let task =
        consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()).unwrap();
    assert_eq!(task.command_text().unwrap(), command);
    let output = Command::new(shell)
        .current_dir(&root)
        .arg("-c")
        .arg(task.command_text().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        root.to_str().unwrap()
    );
    assert!(matches!(
        consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()),
        Err(EscalationRefusal::Consumed)
    ));
}

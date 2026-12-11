use super::*;
use crate::bash_background::{BashShell, HardKill, TaskRegistryAccess, TaskSlot};
use crate::bash_permissions::host_lane_analyzer::analyze;
use std::os::unix::fs::PermissionsExt;

const HEADER: &str = "sandbox escape: ran outside the sandbox (programs allowed for this project)";

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn launch(
    ctx: &SandboxFixture,
    plan: SpawnPlan,
    command: &str,
    root: &Path,
    session: &str,
    pty: bool,
    limit: Option<u64>,
) -> crate::bash_background::registry::BgTaskSnapshot {
    let task_id = plan.prepared_task().unwrap().paths().task_id.clone();
    let registry = ctx.bash_background();
    let launched = if pty {
        // The verified shell, not this caller-supplied spelling, must run.
        registry.spawn_pty_with_shell(
            plan,
            command,
            BashShell::Bash,
            "/bin/sh".into(),
            session.into(),
            root.into(),
            Default::default(),
            HardKill::Default,
            limit,
            root.into(),
            4,
            false,
            true,
            Some(root.into()),
            24,
            80,
        )
    } else {
        let shell = plan.host_shell_path().unwrap().to_path_buf();
        registry.spawn_with_shell_in_slot(
            plan,
            command,
            BashShell::Bash,
            shell,
            session.into(),
            root.into(),
            Default::default(),
            HardKill::Default,
            limit,
            root.into(),
            TaskSlot::Foreground,
            false,
            true,
            Some(root.into()),
        )
    }
    .unwrap();
    assert_eq!(launched, task_id);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = registry
            .status(&launched, session, None, None, 4096)
            .unwrap();
        if snapshot.exit_code.is_some() {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "{command} did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sandbox_escape_list_launch_binds_pins_in_both_wrappers_and_ptys() {
    for (command, pty, limit, delete, expected_exit, expected_runs) in [
        ("fixture", false, None, false, 37, 1),
        (
            "fixture ok | fixture ok && fixture",
            false,
            None,
            false,
            37,
            3,
        ),
        ("fixture", true, None, false, 37, 1),
        (
            "fixture ok | fixture ok && fixture",
            true,
            Some(256),
            false,
            37,
            3,
        ),
        ("fixture remove; fixture", true, Some(256), true, 127, 1),
        ("fixture remove; fixture", false, None, true, 127, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ctx = SandboxFixture::strict(root.clone());
        let principal = AuthenticatedPrincipal::FirstParty;
        let shell = Path::new("/bin/bash").canonicalize().unwrap();
        let early = root.join("early");
        let late = root.join("late ' and\nnewline");
        std::fs::create_dir(&early).unwrap();
        std::fs::create_dir(&late).unwrap();
        let selected = late.join("fixture");
        script(
            &selected,
            "printf '%s\\n' selected >> ran\ncase ${1-} in ok) exit 0;; remove) /bin/rm -- \"$0\"; exit 0;; esac\nexit 37",
        );
        let mut environment = ChildEnvironment::new();
        environment.insert(
            "PATH".into(),
            std::env::join_paths([
                early.as_path(),
                late.as_path(),
                Path::new("/bin"),
                Path::new("/usr/bin"),
            ])
            .unwrap(),
        );
        let session = "list-pin-session";
        let payload = sandbox_escape::EscapePayload::prepare(&root, session, &environment).unwrap();
        let checked_env = payload.environment().clone();
        let analysis = analyze(
            command,
            BashShell::Bash,
            &shell,
            &root,
            &checked_env,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(analysis.programs, [selected.clone()].into());
        let grant_id = payload
            .mint_list_match(
                &ctx,
                &principal,
                command.as_bytes(),
                &root,
                &root,
                &shell,
                analysis,
            )
            .unwrap();
        let task_id = ctx.escalation_grants().inner_lock().grants[&grant_id]
            .task_id
            .clone();
        script(&early.join("fixture"), "echo planted >> ran; exit 45");
        let attempt = HostEscalationAttempt {
            grant_id,
            command: command.as_bytes().to_vec(),
            root: root.clone(),
            cwd: root.clone(),
            shell_path: shell.clone(),
            environment,
        };
        let plan = resolve_sandbox_spawn(
            &ctx,
            &principal,
            RequestedSandboxTier::Host,
            if pty {
                SandboxTaskKind::BashPty
            } else {
                SandboxTaskKind::BashForeground
            },
            &root,
            Some(&attempt),
        );
        let prepared = plan.prepared_task().unwrap();
        assert_eq!(prepared.environment(), &checked_env);
        assert_eq!(prepared.paths().task_id, task_id);
        let pipeline = prepared.paths().pipeline_status.clone();
        let snapshot = launch(&ctx, plan, command, &root, session, pty, limit);
        assert_eq!(
            snapshot.exit_code,
            Some(expected_exit),
            "{command}, pty={pty}, {limit:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("ran")).unwrap(),
            "selected\n".repeat(expected_runs)
        );
        assert_eq!(!selected.exists(), delete);
        let output = std::fs::read_to_string(snapshot.output_path.unwrap()).unwrap();
        assert_eq!(output.lines().next(), Some(HEADER));
        assert_eq!(output.matches(HEADER).count(), 1);
        if !pty && command.contains('|') {
            assert!(
                !std::fs::read(&pipeline).unwrap().is_empty(),
                "the capture wrapper did not publish its statuses"
            );
        }
        assert!(matches!(
            consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()),
            Err(EscalationRefusal::Consumed)
        ));
    }
}

#[test]
fn sandbox_escape_list_prefix_pins_in_posix_startup_and_fails_closed() {
    use crate::bash_background::persistence;
    for (name, pty) in [
        ("POSIXLY_CORRECT", false),
        ("POSIXLY_CORRECT", true),
        ("POSIX_PEDANTIC", false),
        ("POSIX_PEDANTIC", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ctx = SandboxFixture::strict(root.clone());
        let shell = Path::new("/bin/bash").canonicalize().unwrap();
        let session = "posix-pins";
        let mut environment = ChildEnvironment::new();
        environment.insert("PATH".into(), root.as_os_str().into());
        let selected = root.join("fixture");
        script(&selected, "touch selected");
        let command = "fixture";
        let pins = analyze(
            command,
            BashShell::Bash,
            &shell,
            &root,
            &environment,
            |_, _| Ok(()),
        )
        .unwrap()
        .pin_prefix;
        std::fs::rename(&selected, root.join("saved")).unwrap();
        script(&selected, "printf '%s' decoy > ran");
        // Pin a missing file and keep its basename available via PATH. Build
        // the launcher payload directly: program authorization must reject
        // the POSIX startup variables rather than minting a list grant.
        let missing = root.join("missing").join("fixture");
        let pins = pins.replace(selected.to_str().unwrap(), missing.to_str().unwrap());
        environment.insert(name.into(), "1".into());
        for (prefix, expected) in [(pins, 127), ("builtin false || exit 126\n".into(), 126)] {
            let task = persistence::allocate_task_layout(&root, session).unwrap();
            let payload = materialize_payload(
                task,
                command.as_bytes(),
                prefix.as_bytes(),
                &root,
                &root,
                &AuthenticatedPrincipal::FirstParty,
                &shell,
                &environment,
            )
            .unwrap();
            let plan = SpawnPlan::Host {
                shell_path: shell.clone(),
                environment: environment.clone(),
            }
            .with_prepared_task(payload);
            let snapshot = launch(&ctx, plan, command, &root, session, pty, Some(256));
            assert_eq!(snapshot.exit_code, Some(expected), "{name}, pty={pty}");
            assert!(!root.join("ran").exists(), "Bash searched PATH again");
        }
    }
}

#[test]
fn sandbox_escape_list_probe_drop_leaves_provider_layout_to_card_grant() {
    use crate::bash_background::persistence;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ctx = SandboxFixture::strict(root.clone());
    let principal = AuthenticatedPrincipal::FirstParty;
    let shell = Path::new("/bin/bash").canonicalize().unwrap();
    let session = "card-layout";
    let layout = crate::shell_env_provider::PreflightLayout::create().unwrap();
    let layout_path = layout.path().to_path_buf();
    let weak = Arc::downgrade(&layout);
    let mut environment = ChildEnvironment::new();
    environment.insert("PROVIDER_TEMP".into(), layout_path.as_os_str().into());
    let payload = sandbox_escape::EscapePayload::prepare(&root, session, &environment).unwrap();
    let task_dir = persistence::session_tasks_dir(&root, session);
    let probe_dir = std::fs::read_dir(&task_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_type().unwrap().is_dir())
        .unwrap()
        .path();
    assert!(probe_dir.exists());
    drop(payload);
    assert!(!probe_dir.exists());
    assert!(ctx.escalation_grants().inner_lock().grants.is_empty());

    let command = b"/bin/pwd";
    let grant_id = sandbox_escape::mint_host_escape_card(
        &ctx,
        &principal,
        command,
        &root,
        &root,
        &shell,
        &environment,
        &root,
        session,
        |_| None,
    )
    .unwrap();
    save_provider_approval(
        &ctx,
        &grant_id,
        ProviderApprovalSnapshot {
            input: Default::default(),
            environment: environment.clone(),
            failure: None,
            preflight_layout: Some(layout),
        },
    );
    assert_eq!(weak.strong_count(), 1);
    assert!(layout_path.exists());
    let task_id = ctx.escalation_grants().inner_lock().grants[&grant_id]
        .task_id
        .clone();
    let task = persistence::resolve_uninitialized_task_layout(&task_dir, &task_id).unwrap();
    sandbox_escape::refuse_host_escape(&ctx, &grant_id);
    assert_eq!(weak.strong_count(), 0);
    assert!(!layout_path.exists());
    assert!(!task.paths.dir.exists());
    let attempt = HostEscalationAttempt {
        grant_id,
        command: command.to_vec(),
        root: root.clone(),
        cwd: root,
        shell_path: shell,
        environment,
    };
    assert!(matches!(
        consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now()),
        Err(EscalationRefusal::Consumed)
    ));
}

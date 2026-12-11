use super::*;
use crate::bash_background::{BashShell, HardKill, TaskRegistryAccess, TaskSlot};
use crate::bash_permissions::host_lane_analyzer::analyze;
use std::os::unix::fs::PermissionsExt;

const HEADER: &str = "sandbox escape: ran outside the sandbox (programs allowed for this project)";

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
        let registry = ctx.bash_background();
        let launched = if pty {
            // Deliberately pass another launch spelling. The verified plan,
            // not the caller's spelling, selects the shell for both PTY paths.
            registry.spawn_pty_with_shell(
                plan,
                command,
                BashShell::Bash,
                "/bin/sh".into(),
                session.into(),
                root.clone(),
                Default::default(),
                HardKill::Default,
                limit,
                root.clone(),
                4,
                false,
                true,
                Some(root.clone()),
                24,
                80,
            )
        } else {
            registry.spawn_with_shell_in_slot(
                plan,
                command,
                BashShell::Bash,
                shell,
                session.into(),
                root.clone(),
                Default::default(),
                HardKill::Default,
                limit,
                root.clone(),
                TaskSlot::Foreground,
                false,
                true,
                Some(root.clone()),
            )
        }
        .unwrap();
        assert_eq!(launched, task_id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let snapshot = loop {
            let snapshot = registry
                .status(&launched, session, None, None, 4096)
                .unwrap();
            if snapshot.exit_code.is_some() {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "{command} did not exit");
            std::thread::sleep(Duration::from_millis(20));
        };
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

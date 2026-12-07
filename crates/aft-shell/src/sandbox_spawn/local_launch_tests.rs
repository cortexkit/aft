use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn legacy_relaxed_local_launch_restores_and_passes_standard_to_the_launcher() {
    let storage = tempfile::tempdir().unwrap();
    let root = storage.path().canonicalize().unwrap();
    let task = crate::bash_background::persistence::create_task_layout(
        &root,
        "legacy-local-launch",
        "bash-0123456789abcdef",
    )
    .unwrap();
    let launcher_path = root.join("launcher");
    // The test launcher forwards the target without requiring an OS sandbox backend.
    std::fs::write(&launcher_path, b"#!/bin/sh\nshift 4\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&launcher_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    let command = b"printf legacy-fallback";
    let principal = AuthenticatedPrincipal::FirstParty;
    let shell_path = Path::new("/bin/sh");
    let prepared = prepare_task_payload(
        &task,
        command,
        &root,
        &root,
        &principal,
        shell_path,
        &ChildEnvironment::new(),
    )
    .unwrap();
    let profile = SandboxProfile::build(
        vec![root.clone()],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        root.clone(),
    )
    .unwrap();
    let snapshot = SavedLocalLaunch {
        policy: SavedSpawnPolicy::Launcher {
            profile: profile.clone(),
            #[cfg(target_os = "linux")]
            launcher_identity: super::super::launcher_image::LauncherIdentity::capture(
                &launcher_path,
            ),
            launcher_path: launcher_path.clone(),
        },
        root: root.clone(),
        cwd: root.clone(),
        principal,
        shell_path: shell_path.into(),
        environment: prepared.environment().clone().into_iter().collect(),
        command: command.to_vec(),
        payload_digest: *prepared.0.digest.as_bytes(),
        linux_scope: false,
        linux_scope_max_runtime_secs: default_scope_max_runtime_secs(),
        memory_limit_mib: None,
    };
    // The pre-upgrade writer had the same JSON fields; the newer linux_mounts
    // field is absent here. Substitute only the old enum's wire spelling.
    let json = serde_json::to_string(&snapshot).unwrap();
    assert!(json.contains(r#""mode":"strict""#));
    let legacy = json.replacen(r#""mode":"strict""#, r#""mode":"relaxed""#, 1);
    let bytes = legacy.as_bytes();
    crate::bash_background::persistence::create_control_file(
        &task.dirs,
        REMOTE_LOCAL_LAUNCH,
        bytes,
    )
    .unwrap();
    let mut hash = blake3::Hasher::new();
    hash.update(task.paths.task_id.as_bytes());
    hash.update(bytes);

    let (plan, shell, _, _, _, _) =
        restore_local_launch(&task, hash.finalize().to_hex().as_str()).unwrap();
    let mut expected = profile;
    expected.mode = SandboxMode::Standard;
    let SpawnPlan::Launcher { profile, .. } = plan.policy() else {
        panic!("expected a restored launcher plan");
    };
    assert_eq!(profile, &expected);

    let (program, args, _) = command_argv_for_plan(
        &plan,
        shell.as_os_str(),
        &["-c".into(), std::str::from_utf8(command).unwrap().into()],
        &task.paths.json,
        None,
    )
    .unwrap();
    assert_eq!(program, launcher_path.as_os_str());
    assert_eq!(args[0], "sandbox-launch");
    assert_eq!(args[1], "--profile-json");
    let launched_profile: SandboxProfile = serde_json::from_str(args[2].to_str().unwrap()).unwrap();
    assert_eq!(launched_profile, expected);
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"legacy-fallback");

    let saved = std::fs::read(task.paths.control_dir.join(REMOTE_LOCAL_LAUNCH)).unwrap();
    assert_eq!(saved, bytes);
}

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
    let plan = SpawnPlan::Launcher {
        profile,
        launcher_path: launcher_path.clone(),
        task_launcher: None,
    }
    .with_prepared_task(prepared);
    let SpawnPlan::Launcher { profile, .. } = plan.policy() else {
        panic!("expected a prepared launcher plan");
    };
    save_local_launch(
        &plan,
        &root,
        &root,
        &principal,
        shell_path,
        false,
        None,
        default_scope_max_runtime_secs(),
    )
    .unwrap();
    // The pre-upgrade writer had the same JSON fields; the newer linux_mounts
    // field is absent here. Substitute only the old enum's wire spelling.
    let saved_path = task.paths.control_dir.join(REMOTE_LOCAL_LAUNCH);
    let json = std::fs::read_to_string(&saved_path).unwrap();
    assert!(json.contains(r#""mode":"strict""#));
    let legacy = json.replacen(r#""mode":"strict""#, r#""mode":"relaxed""#, 1);
    let bytes = legacy.as_bytes();
    std::fs::write(&saved_path, bytes).unwrap();
    let mut hash = blake3::Hasher::new();
    hash.update(task.paths.task_id.as_bytes());
    hash.update(bytes);

    let (plan, shell, _, _, _, _) =
        restore_local_launch(&task, hash.finalize().to_hex().as_str()).unwrap();
    let mut expected = profile.clone();
    expected.mode = SandboxMode::Standard;
    let SpawnPlan::Launcher { profile, .. } = plan.policy() else {
        panic!("expected a restored launcher plan");
    };
    let distinct_read_grants = |mut profile: SandboxProfile| {
        // Linux adds the payload's exact read grants again when it reattaches it.
        profile.data_policy.read_allow.sort_unstable();
        profile.data_policy.read_allow.dedup();
        profile
    };
    assert_eq!(
        distinct_read_grants(profile.clone()),
        distinct_read_grants(expected)
    );

    let prepared = plan.prepared_task().unwrap();
    let restored_command = std::str::from_utf8(&prepared.0.command_bytes).unwrap();
    let (program, args, _) = command_argv_for_plan(
        &plan,
        shell.as_os_str(),
        &["-c".into(), restored_command.into()],
        &task.paths.json,
        None,
    )
    .unwrap();
    assert_eq!(program, launcher_path.as_os_str());
    assert_eq!(args[0], "sandbox-launch");
    assert_eq!(args[1], "--profile-json");
    let launched_profile: SandboxProfile = serde_json::from_str(args[2].to_str().unwrap()).unwrap();
    assert_eq!(&launched_profile, profile);
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"legacy-fallback");

    let saved = std::fs::read(saved_path).unwrap();
    assert_eq!(saved, bytes);
}

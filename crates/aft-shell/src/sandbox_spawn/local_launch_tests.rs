use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn legacy_relaxed_local_launch_runs_with_its_saved_launcher() {
    if let Ok(profile) = std::env::var("AFT_TEST_LEGACY_LAUNCHER_PROFILE") {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum LegacyMode {
            Off,
            Relaxed,
            Strict,
        }
        #[derive(serde::Deserialize)]
        struct LegacyProfile {
            mode: LegacyMode,
        }
        let LegacyProfile { mode } =
            serde_json::from_str(&profile).expect("old launcher rejected the profile");
        assert!(matches!(mode, LegacyMode::Relaxed));
        eprintln!("old launcher accepted relaxed");
        return;
    }

    let storage = tempfile::tempdir().unwrap();
    let root = storage.path().canonicalize().unwrap();
    let task = crate::bash_background::persistence::create_task_layout(
        &root,
        "legacy-local-launch",
        "bash-0123456789abcdef",
    )
    .unwrap();
    let launcher_path = root.join("launcher");
    // Parse the profile with the old enum before forwarding to the target.
    std::fs::write(
        &launcher_path,
        b"#!/bin/sh\n\
          AFT_TEST_LEGACY_LAUNCHER_PROFILE=\"$3\" \"$AFT_TEST_LAUNCHER_TEST_BIN\" --exact --nocapture \
          sandbox_spawn::local_launch::tests::legacy_relaxed_local_launch_runs_with_its_saved_launcher >&2 || exit 78\n\
          shift 3\n\
          if [ \"$1\" = --failure-fd ]; then shift 2; fi\n\
          [ \"$1\" = -- ] || exit 78\n\
          shift\nexec \"$@\"\n",
    )
    .unwrap();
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
    let plan =
        SpawnPlan::launcher_for_test(profile, launcher_path.clone()).with_prepared_task(prepared);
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
        true,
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
    let mut expected_wire = serde_json::to_value(profile).unwrap();
    expected_wire["mode"] = "relaxed".into();
    for marker_fds in [None, Some((CHILD_EXIT_FD, CHILD_FAILURE_FD))] {
        let (program, args, _) = command_argv_for_plan(
            &plan,
            shell.as_os_str(),
            &["-c".into(), restored_command.into()],
            &task.paths.json,
            marker_fds,
        )
        .unwrap();
        let profile_arg = if marker_fds.is_some() {
            // Restarted background fallbacks spawn through the supervisor.
            assert_eq!(program, "/bin/sh");
            assert_eq!(args[3], launcher_path.as_os_str());
            &args[4]
        } else {
            assert_eq!(program, launcher_path.as_os_str());
            assert_eq!(args[0], "sandbox-launch");
            assert_eq!(args[1], "--profile-json");
            &args[2]
        };
        let output = Command::new(program)
            .args(&args)
            .env(
                "AFT_TEST_LAUNCHER_TEST_BIN",
                std::env::current_exe().unwrap(),
            )
            .current_dir(&root)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "launcher failed with {}: {stderr}",
            output.status
        );
        assert!(stderr.contains("old launcher accepted relaxed"));
        assert!(!args.contains(&"--report-file".into()), "{args:?}");
        assert_eq!(output.stdout, b"legacy-fallback");
        let launched_profile: serde_json::Value =
            serde_json::from_str(profile_arg.to_str().unwrap()).unwrap();
        assert_eq!(launched_profile, expected_wire);
    }

    let saved = std::fs::read(saved_path).unwrap();
    assert_eq!(saved, bytes);
}

#[test]
fn a_snapshot_from_before_the_report_file_never_passes_that_option() {
    let folder = tempfile::tempdir().unwrap();
    let policy = SavedSpawnPolicy::Launcher {
        profile: SandboxProfile::build(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            folder.path().to_owned(),
        )
        .unwrap(),
        launcher_path: "/aft".into(),
        #[cfg(target_os = "linux")]
        launcher_identity: None,
        report_file: true,
    };
    assert!(wire_mode(&policy) == LauncherWireMode::Current);
    let mut saved = serde_json::to_value(policy).unwrap();
    saved["Launcher"]
        .as_object_mut()
        .unwrap()
        .remove("report_file")
        .unwrap();
    let older: SavedSpawnPolicy = serde_json::from_value(saved).unwrap();
    assert!(wire_mode(&older) == LauncherWireMode::WithoutReportFile);
}

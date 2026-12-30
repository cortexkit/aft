// Local secret delivery: proxy custody, Windows call Jobs and helper listener lifetimes.

#[cfg(windows)]
fn windows_confinement_timeout_diagnostics(
    registry: &BgTaskRegistry,
    task_id: &str,
    case: &str,
) -> String {
    let task = registry
        .task(task_id)
        .expect("confinement task is registered");
    let (pid, status) = {
        let state = task.lock_state().unwrap();
        (state.metadata.child_pid, state.metadata.status.clone())
    };
    let mut diagnostic =
        format!("{case}; task={task_id}; status={status:?}; shell_pid={pid:?}\n");
    for (label, path) in [
        ("stdout", &task.paths.stdout),
        ("stderr", &task.paths.stderr),
        ("exit marker", &task.paths.exit),
    ] {
        diagnostic.push_str(&format!(
            "{label} ({}): {:?}\n",
            path.display(),
            fs::read_to_string(path)
        ));
    }
    if let Some(pid) = pid {
        use std::os::windows::process::CommandExt;
        diagnostic.push_str(&format!("shell_alive={}\n", is_process_alive(pid)));
        // ProcessThread exposes the kernel's wait reason without suspending
        // or resuming the target, preserving the failure for diagnosis.
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ $p=[Diagnostics.Process]::GetProcessById({pid}); $p.Refresh(); Write-Output ('shell_image=' + $p.MainModule.FileName); $suspended=0; foreach ($t in $p.Threads) {{ $reason=if ($t.ThreadState -eq [Diagnostics.ThreadState]::Wait) {{ $t.WaitReason }} else {{ 'not-waiting' }}; if ($reason -eq [Diagnostics.ThreadWaitReason]::Suspended) {{ $suspended++ }}; Write-Output ('thread=' + $t.Id + ' state=' + $t.ThreadState + ' wait_reason=' + $reason) }}; Write-Output ('suspended_threads=' + $suspended) }} catch {{ Write-Output ('thread_state_unavailable=' + $_); exit 1 }}"
        );
        let powershell = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        match std::process::Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .output()
        {
            Ok(output) => diagnostic.push_str(&format!(
                "thread query exit={}; stdout={}; stderr={}\n",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            )),
            Err(error) => diagnostic.push_str(&format!("thread_state_unavailable={error}\n")),
        }
    }
    diagnostic
}

#[cfg(windows)]
fn wait_for_windows_confinement_file(
    path: &Path,
    registry: &BgTaskRegistry,
    task_id: &str,
    case: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(content) = fs::read_to_string(path) {
            if !content.trim().is_empty() {
                return content;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for non-empty {}\n{}",
            path.display(),
            windows_confinement_timeout_diagnostics(registry, task_id, case)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn wait_for_windows_confinement_success(
    registry: &BgTaskRegistry,
    task_id: &str,
    root: &Path,
    case: &str,
) -> BgTaskSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    // The wrapper can write its exit marker before AFT has read and masked all
    // the output. Wait for the registry to publish the complete result.
    loop {
        let snapshot = registry
            .status(task_id, "session", Some(root), Some(root), 8192)
            .expect("confinement task is visible to status");
        if snapshot.info.status.is_terminal() {
            assert_eq!(snapshot.info.status, BgTaskStatus::Completed, "{case}: {snapshot:?}");
            assert_eq!(snapshot.exit_code, Some(0), "{case}: {snapshot:?}");
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for registry completion\n{}",
            windows_confinement_timeout_diagnostics(registry, task_id, case)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn wait_for_windows_confinement_job_release(task: &BgTask, case: &str) {
    let job = task.local_secret_job.lock().unwrap();
    let (job, _) = task
        .local_secret_job_released
        .wait_timeout_while(job, Duration::from_secs(30), |job| job.is_some())
        .unwrap();
    assert!(
        job.is_none(),
        "terminal task must release the registry's Job handle; {case}"
    );
}

pub(super) fn local_proxy_test_call() -> crate::local_secret::eligibility::EligibleCall {
    let stamp = serde_json::from_value(serde_json::json!({
        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
        "owner_authorized":true,"kind":"head","ref":"local-proxy-failure","scope_epoch":1
    }))
    .unwrap();
    let scope = crate::secret::SecretScope::from_stamp(&stamp);
    crate::local_secret::eligibility::EligibleCall {
        scopes: crate::secret::eligibility::CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        form: crate::secret::eligibility::EligibilityForm::DirectHead,
        upstream_ssh_auth_sock: None,
    }
}

#[cfg(unix)]
#[test]
fn timeout_kill_keeps_its_outcome_when_helper_shutdown_makes_the_command_exit() {
    use crate::local_secret::{helper::Listener, refusal::Program};

    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let root = tempfile::tempdir().unwrap();
    let sockets = tempfile::tempdir_in(crate::local_secret::helper::socket_parent()).unwrap();
    let listener = Listener::bind(
        sockets.path(),
        Program::Ssh,
        Arc::new(|_, _| Ok(())),
        Arc::new(|_| Box::pin(async { Ok(()) })),
    )
    .unwrap();
    let endpoint = listener.endpoint().display().to_string();
    let command = format!("while [ -S '{endpoint}' ]; do sleep 0.01; done; exit 1");
    let task_id = spawn_unsandboxed_for_kill_test(&registry, root.path(), &command);
    registry
        .attach_local_secret_listener(&task_id, listener)
        .unwrap();
    let task = registry.task_for_test(&task_id).unwrap();
    let (reached, release) = install_kill_signal_gate_for_test(&task_id);
    let killer_registry = registry.clone();
    let killer_task_id = task_id.clone();
    let killer =
        std::thread::spawn(move || killer_registry.kill_for_timeout(&killer_task_id, "session"));
    reached.recv_timeout(Duration::from_secs(10)).unwrap();

    // Let the command report its exit after helper revocation, with the kill
    // paused before it can send a signal.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(marker) = read_exit_marker(&task.paths).unwrap() {
            assert_eq!(marker, ExitMarker::Code(1));
            break;
        }
        assert!(Instant::now() < deadline, "command did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    release.send(()).unwrap();

    killer.join().unwrap().unwrap();
    let outcome = registry.status(&task_id, "session", None, None, 0).unwrap();
    assert_eq!(outcome.info.status, BgTaskStatus::TimedOut);
    assert_eq!(outcome.exit_code, Some(124));
    assert!(!outcome.timeout_waiting_on_local_approval);
}

#[test]
fn local_proxy_failed_launch_rolls_back_registered_listener_signer_and_bundle() {
    let directory = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let captured = Arc::new(Mutex::new(None::<super::super::secrets::SharedRuntime>));
    let snapshot = captured.clone();
    #[cfg(unix)]
    let socket = Arc::new(Mutex::new(None::<PathBuf>));
    #[cfg(unix)]
    let captured_socket = socket.clone();
    AFTER_PROXY_REGISTRATION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |runtime| {
            assert!(runtime.lock().unwrap().resources().1);
            #[cfg(unix)]
            {
                let endpoint = runtime.lock().unwrap().ssh_endpoint().unwrap();
                assert!(endpoint.exists());
                *captured_socket.lock().unwrap() = Some(endpoint);
            }
            *snapshot.lock().unwrap() = Some(runtime.clone());
        }))
    });
    let _call = super::super::secrets::local_call_scope(Some(local_proxy_test_call()));
    #[cfg(unix)]
    let (shell, path, command) = (
        super::super::BashShell::Bash,
        PathBuf::from("/bin/sh"),
        "true",
    );
    #[cfg(windows)]
    let (shell, path, command) = (
        super::super::BashShell::Powershell,
        PathBuf::from("pwsh.exe"),
        "$null",
    );
    let error = registry
        .spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            command,
            shell,
            path,
            "session".into(),
            directory.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            directory.path().into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(directory.path().into()),
            false,
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected failure after proxy registration"),
        "{error}"
    );
    assert!(registry.inner.secret_proxies.lock().unwrap().is_empty());
    #[cfg(unix)]
    {
        let socket = socket.lock().unwrap().take().unwrap();
        assert!(!socket.exists());
        assert!(!socket.parent().unwrap().exists());
    }
    let snapshot = captured.lock().unwrap().take().unwrap();
    let runtime = snapshot.lock().unwrap();
    let (bundle, signer) = runtime.resources();
    assert!(!signer, "a retained owner still holds the signing key");
    assert!(!bundle.exists());
    assert!(std::net::TcpStream::connect(runtime.address()).is_err());
    assert!(
        !bundle.with_file_name("git-ca-key.pem").exists(),
        "signer must never be serialized"
    );
}

#[cfg(windows)]
#[test]
fn local_proxy_windows_stdin_reading_cmd_receives_eof_after_release() {
    let directory = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let _call = super::super::secrets::local_call_scope(Some(local_proxy_test_call()));
    let id = registry
        .spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            "findstr . >NUL & echo stdin-eof",
            super::super::BashShell::Bash,
            "cmd.exe".into(),
            "session".into(),
            directory.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            directory.path().into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(directory.path().into()),
            false,
        )
        .unwrap();
    let task = registry.task(&id).unwrap();
    wait_for_windows_confinement_success(&registry, &id, directory.path(), "stdin EOF");
    let output = std::fs::read_to_string(&task.paths.stdout).unwrap();
    assert!(output.contains("stdin-eof"), "{output}");
}

#[cfg(windows)]
#[test]
fn local_secret_windows_piped_capture_scrubs_stdout_and_stderr() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let registry = BgTaskRegistry::default();
    registry.set_local_secret_scrubbing(true);
    let call = local_proxy_test_call();
    let secret = b"windows-output-mask-4581";
    fs::write(root.join("fixture"), secret).unwrap();
    let label = registry
        .register_local_secret_mask(
            "session",
            call.scopes.lifetime.stamp(),
            "0123456789abcdef0123456789abcdef",
            secret,
        )
        .unwrap();
    let _call = super::super::secrets::local_call_scope(Some(call));
    let id = registry
        .spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            "$value = Get-Content -LiteralPath 'fixture' -Raw; [Console]::Out.Write($value); [Console]::Error.Write($value)",
            super::super::BashShell::Powershell,
            "pwsh.exe".into(),
            "session".into(),
            root.into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            root.into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(root.into()),
            false,
        )
        .unwrap();
    let task = registry.task(&id).unwrap();
    let status = wait_for_windows_confinement_success(&registry, &id, root, "masked output");
    let expected = secret_rules::scrub::placeholder_for(&label);
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), expected);
    assert_eq!(fs::read(&task.paths.stderr).unwrap(), expected);
    assert!(!status.output_preview.contains(std::str::from_utf8(secret).unwrap()));
}

#[cfg(target_os = "macos")]
#[test]
fn local_proxy_failed_pty_setup_rolls_back_registered_resources() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let layout = super::super::persistence::allocate_task_layout(&root, "session").unwrap();
    let environment =
        crate::sandbox_spawn::approved_payload_environment(&HashMap::new(), &root);
    let prepared = crate::sandbox_spawn::prepare_task_payload(
        &layout,
        b"true",
        &root,
        &root,
        &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        Path::new("/bin/sh"),
        &environment,
    )
    .unwrap();
    // Use the native launcher in Off mode so sandbox setup does not affect
    // the test of rollback after PTY setup fails.
    let profile = serde_json::from_value(serde_json::json!({
        "v":crate::sandbox_profile::SANDBOX_PROFILE_VERSION,"mode":"off","worker_jail":false,
        "data_policy":{"deny":[],"read_allow":[],"write_allow":[]},
        "writable_roots":[root],"write_deny":[],"write_deny_nested":[],"read_allow":[],"read_deny":[],"socket_deny":[],
        "cache_roots":[],"temp_dir":layout.paths.io_dir,
    })).unwrap();
    let launcher =
        cortexkit_test_support::cargo_profile_dir_of(&std::env::current_exe().unwrap())
            .unwrap()
            .join("aft");
    assert!(launcher.is_file());
    // macOS assesses a freshly linked binary on its first exec, which can take
    // longer than the 5-second proxy readiness wait. This test is about
    // rollback after PTY setup fails, so launch once first to pay that cost
    // outside the timed wait.
    {
        use crate::process_spawn::CommandExt as _;
        let warmed = std::process::Command::new(&launcher)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output_locked()
            .unwrap();
        assert!(warmed.status.success(), "{warmed:?}");
    }
    let mut plan = SpawnPlan::launcher_for_test(profile, launcher).with_prepared_task(prepared);
    let _call = super::super::secrets::local_call_scope(Some(local_proxy_test_call()));
    super::super::secrets::prepare_local(&mut plan, &layout, "", &HashMap::new(), &root)
        .unwrap()
        .unwrap();
    let registry = BgTaskRegistry::default();
    let captured = Arc::new(Mutex::new(None::<super::super::secrets::SharedRuntime>));
    let snapshot = captured.clone();
    AFTER_PROXY_REGISTRATION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |runtime| {
            *snapshot.lock().unwrap() = Some(runtime.clone());
        }))
    });
    let error = registry
        .spawn_pty_with_shell_typed(
            plan,
            "true",
            super::super::BashShell::Bash,
            "/bin/sh".into(),
            "session".into(),
            root.clone(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            root.clone(),
            1,
            false,
            false,
            Some(root),
            24,
            80,
            false,
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected failure after proxy registration"),
        "{error}"
    );
    assert!(registry.inner.secret_proxies.lock().unwrap().is_empty());
    let snapshot = captured.lock().unwrap().take().unwrap();
    let runtime = snapshot.lock().unwrap();
    let (bundle, signer) = runtime.resources();
    assert!(!bundle.exists());
    assert!(!signer);
    assert!(std::net::TcpStream::connect(runtime.address()).is_err());
}

#[cfg(windows)]
#[test]
fn local_proxy_windows_all_tiers_receive_git_config_and_task_owned_runtime() {
    use crate::local_secret::{
        caller::ProcessIdentity, eligibility::EligibleCall, refusal::Program,
    };
    let stamp = serde_json::from_value(serde_json::json!({
        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
        "owner_authorized":true,"kind":"head","ref":"local-proxy-registry","scope_epoch":1
    }))
    .unwrap();
    let scope = crate::secret::SecretScope::from_stamp(&stamp);
    let call = EligibleCall {
        scopes: crate::secret::eligibility::CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        form: crate::secret::eligibility::EligibilityForm::DirectHead,
        upstream_ssh_auth_sock: None,
    };
    let mut command = std::process::Command::new("powershell.exe");
    crate::sandbox_spawn::apply_sandbox_environment(
        &SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Standard,
            worker_gh_fence: false,
        },
        &mut command,
        &HashMap::new(),
    );
    let host_environment = command
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.unwrap().to_owned()))
        .collect();
    for plan in [
        SpawnPlan::Unsandboxed,
        SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Standard,
            worker_gh_fence: false,
        },
        SpawnPlan::Host {
            shell_path: "powershell.exe".into(),
            environment: host_environment,
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("git-environment.json");
        let release = dir.path().join("release");
        let quote = |path: &Path| path.display().to_string().replace('\'', "''");
        let command = format!("$facts = [pscustomobject]@{{ count=$env:GIT_CONFIG_COUNT; key0=$env:GIT_CONFIG_KEY_0; proxy=$env:GIT_CONFIG_VALUE_0; key1=$env:GIT_CONFIG_KEY_1; ca=$env:GIT_CONFIG_VALUE_1; key2=$env:GIT_CONFIG_KEY_2; helper=$env:GIT_CONFIG_VALUE_2; askpass=$env:GIT_ASKPASS; agent=$env:SSH_AUTH_SOCK; pid=$PID }}; [IO.File]::WriteAllText('{}', ($facts | ConvertTo-Json -Compress)); while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 20 }}", quote(&marker), quote(&release));
        let host = matches!(plan, SpawnPlan::Host { .. });
        let registry = BgTaskRegistry::default();
        let _call = super::super::secrets::local_call_scope(Some(call.clone()));
        let spawned = registry
            .spawn_with_shell_in_slot_typed(
                plan,
                &command,
                super::super::BashShell::Powershell,
                "pwsh.exe".into(),
                "session".into(),
                dir.path().into(),
                HashMap::new(),
                super::super::HardKill::After(Duration::from_secs(90)),
                None,
                dir.path().into(),
                super::super::TaskSlot::Foreground,
                false,
                false,
                Some(dir.path().into()),
                false,
            );
        if host {
            // Windows runs approved host commands only through the verified
            // supervisor plan, so a bare host plan is refused before anything
            // starts, and the local secret proxy prepared for it is released.
            assert_host_plan_refused(spawned, &registry);
            continue;
        }
        let id = spawned.unwrap();
        let facts: serde_json::Value = serde_json::from_str(
            &wait_for_windows_confinement_file(&marker, &registry, &id, "git environment"),
        )
        .unwrap();
        // Three more settings follow when the call's Git is a Git for Windows that
        // the current user can't replace.
        assert!(facts["count"] == "5" || facts["count"] == "8", "{facts}");
        assert_eq!(facts["key0"], "http.proxy");
        assert!(facts["proxy"].as_str().unwrap().starts_with("http://"));
        assert_eq!(facts["key1"], "http.sslCAInfo");
        assert_eq!(facts["key2"], "credential.helper");
        assert!(facts["helper"].as_str().unwrap_or("").is_empty());
        assert!(facts["askpass"].as_str().unwrap_or("").is_empty());
        let agent = facts["agent"].as_str().unwrap();
        assert!(agent.starts_with(r"\\.\pipe\aft-secret-"));
        assert!(std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(agent)
            .is_ok());
        let bundle = Path::new(facts["ca"].as_str().unwrap());
        assert!(fs::metadata(bundle).unwrap().permissions().readonly());
        assert!(!fs::read_to_string(bundle).unwrap().contains("PRIVATE KEY"));
        assert!(registry
            .inner
            .secret_proxies
            .lock()
            .unwrap()
            .contains_key(&id));
        let pid = facts["pid"].as_u64().unwrap() as u32;
        let job = registry.local_secret_job(&id).unwrap();
        let task = registry.task(&id).unwrap();
        let leader = task.lock_state().unwrap().metadata.child_pid.unwrap();
        let session = crate::local_secret::caller::CallSession::with_job(
            ProcessIdentity::of_pid(leader, Program::Git).unwrap(),
            job,
            Program::Git,
        )
        .unwrap();
        session.verify_session(pid, Program::Git).unwrap();
        fs::write(&release, "done").unwrap();
        wait_for_windows_confinement_success(&registry, &id, dir.path(), "git exit");
        wait_for_windows_confinement_job_release(&task, "git exit");
        assert!(!registry
            .inner
            .secret_proxies
            .lock()
            .unwrap()
            .contains_key(&id));
        assert!(!bundle.exists());
    }
}

#[cfg(windows)]
fn assert_host_plan_refused(spawned: Result<String, RegistryError>, registry: &BgTaskRegistry) {
    match spawned {
        Err(RegistryError::Operation(message)) => {
            assert_eq!(message, crate::sandbox_spawn::sandbox_escape::UNAVAILABLE)
        }
        other => panic!("host plan was not refused: {other:?}"),
    }
    assert!(registry.inner.secret_proxies.lock().unwrap().is_empty());
}

#[cfg(windows)]
#[test]
fn local_secret_off_preserves_windows_shell_launch() {
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    };

    let baseline = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    for flags in [baseline, baseline | CREATE_BREAKAWAY_FROM_JOB] {
        assert_eq!(
            super::scope_spawn::windows_secret_creation_flags(flags, false),
            flags
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let quote = |path: &Path| path.display().to_string().replace('\'', "''");
    let command = format!(
        "[IO.File]::WriteAllText('{}','started'); while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 20 }}",
        quote(&started), quote(&release)
    );
    let registry = BgTaskRegistry::default();
    let task_id = registry
        .spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            &command,
            super::super::BashShell::Powershell,
            "pwsh.exe".into(),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(90)),
            None,
            dir.path().into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(dir.path().into()),
            false,
        )
        .unwrap();
    assert_eq!(
        wait_for_windows_confinement_file(&started, &registry, &task_id, "feature off"),
        "started"
    );
    assert!(registry.local_secret_job(&task_id).is_none());
    fs::write(&release, "done").unwrap();
    wait_for_windows_confinement_success(&registry, &task_id, dir.path(), "feature off exit");
}

#[cfg(windows)]
#[test]
fn windows_confinement_first_child_inherits_call_job_for_all_supported_tiers() {
    use crate::local_secret::{
        caller::{CallSession, ProcessIdentity},
        refusal::Program,
        windows_job::ProcessHandle,
    };
    // Host plans replace the entire child environment. Freeze the same
    // Windows child environment that production builds for an isolated call,
    // including its effective PATH and Windows system/profile variables.
    let mut host_command = std::process::Command::new("powershell.exe");
    crate::sandbox_spawn::apply_sandbox_environment(
        &SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Standard,
            worker_gh_fence: false,
        },
        &mut host_command,
        &HashMap::new(),
    );
    let host_environment = host_command
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_owned(),
                value
                    .expect("production child environment has no removals")
                    .to_owned(),
            )
        })
        .collect();
    let plans = [
        (SpawnPlan::Unsandboxed, None),
        (SpawnPlan::Unenforced {
            mode: crate::config::SandboxMode::Standard,
            worker_gh_fence: false,
        }, None),
        (
            SpawnPlan::Host {
                shell_path: "powershell.exe".into(),
                environment: host_environment,
            },
            None,
        ),
        (SpawnPlan::Unsandboxed, Some(1024)),
    ];
    for (plan, memory) in plans {
        let case = format!("plan={plan:?}, memory_limit_mib={memory:?}");
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("first-child");
        let release = dir.path().join("release");
        let quote = |path: &Path| path.display().to_string().replace('\'', "''");
        let command = format!("$child = Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; [IO.File]::WriteAllText('{}', [string]$child.Id); while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 20 }}; Stop-Process -Id $child.Id -Force", quote(&pid_file), quote(&release));
        let host = matches!(plan, SpawnPlan::Host { .. });
        let registry = BgTaskRegistry::default();
        let _call = super::super::secrets::local_call_scope(Some(local_proxy_test_call()));
        let spawned = registry
            .spawn_with_shell_in_slot_typed(
                plan,
                &command,
                super::super::BashShell::Powershell,
                "pwsh.exe".into(),
                "session".into(),
                dir.path().into(),
                HashMap::new(),
                // Leave the shell alive past the marker deadline so timeout
                // diagnostics can distinguish a suspended shell from an exit.
                super::super::HardKill::After(Duration::from_secs(90)),
                memory,
                dir.path().into(),
                super::super::TaskSlot::Foreground,
                false,
                false,
                Some(dir.path().into()),
                false,
            );
        if host {
            // Windows runs approved host commands only through the verified
            // supervisor plan, so a bare host plan is refused before anything
            // starts, and the local secret proxy prepared for it is released.
            assert_host_plan_refused(spawned, &registry);
            continue;
        }
        let task_id = spawned.unwrap();
        let child_pid: u32 =
            wait_for_windows_confinement_file(&pid_file, &registry, &task_id, &case)
                .trim()
                .parse()
                .unwrap();
        let job = registry
            .local_secret_job(&task_id)
            .expect("live task must retain its own Job");
        let process = ProcessHandle::open(child_pid).unwrap();
        assert!(job.contains(&process.0).unwrap());
        let root_pid = registry
            .task(&task_id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .child_pid
            .unwrap();
        let identity = ProcessIdentity::of_pid(root_pid, Program::Ssh).unwrap();
        let session = CallSession::with_job(identity, job.clone(), Program::Ssh).unwrap();
        session.verify_session(child_pid, Program::Ssh).unwrap();
        std::fs::write(&release, "done").unwrap();
        wait_for_windows_confinement_success(&registry, &task_id, dir.path(), &case);
        assert!(
            !job.is_active(),
            "terminal task must revoke existing callers; {case}"
        );
        assert!(
            registry.local_secret_job(&task_id).is_none(),
            "terminal task must refuse a new Job lookup; {case}"
        );
        wait_for_windows_confinement_job_release(&registry.task(&task_id).unwrap(), &case);
    }
}

#[cfg(windows)]
#[test]
fn windows_confinement_terminal_revokes_existing_pipe_and_tcp_callers() {
    use crate::local_secret::{
        caller::{CallSession, ProcessIdentity},
        refusal::Program,
        windows_job::create_helper_pipe,
    };
    use std::os::windows::process::CommandExt;
    use std::{ffi::OsStr, net::TcpListener};
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    };

    struct Peer(std::process::Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release-shell");
    let command = format!(
        "while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 20 }}",
        release.display().to_string().replace('\'', "''")
    );
    let _call = super::super::secrets::local_call_scope(Some(local_proxy_test_call()));
    let task_id = registry
        .spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            &command,
            super::super::BashShell::Powershell,
            "pwsh.exe".into(),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(90)),
            None,
            dir.path().into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(dir.path().into()),
            false,
        )
        .unwrap();
    let task = registry.task(&task_id).unwrap();
    let root_pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
    let job = registry.local_secret_job(&task_id).unwrap();
    let session = CallSession::with_job(
        ProcessIdentity::of_pid(root_pid, Program::Ssh).unwrap(),
        job.clone(),
        Program::Ssh,
    )
    .unwrap();
    let short_name = format!("aft-terminal-{}-{task_id}", std::process::id());
    let pipe = create_helper_pipe(OsStr::new(&format!(r"\\.\pipe\{short_name}")), None).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!("$p=[System.IO.Pipes.NamedPipeClientStream]::new('.', '{short_name}', [System.IO.Pipes.PipeDirection]::InOut); $p.Connect(10000); $c=[System.Net.Sockets.TcpClient]::new('127.0.0.1',{port}); Start-Sleep -Seconds 90");
    let (child, _, _) = crate::windows_shell::spawn_piped_candidates(
        &[crate::windows_shell::WindowsShell::Powershell],
        |shell, breakaway| {
            std::process::Command::new(shell.binary().as_ref())
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .creation_flags(
                    CREATE_NO_WINDOW
                        | CREATE_SUSPENDED
                        | if breakaway {
                            CREATE_BREAKAWAY_FROM_JOB
                        } else {
                            0
                        },
                )
                .spawn()
                .map_err(crate::windows_shell::PipedAttemptError::Spawn)
        },
    )
    .unwrap();
    let mut peer = Peer(child);
    job.assign_and_resume(&mut peer.0).unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(error) => panic!("helper TCP client did not connect: {error}"),
        }
    };
    let pipe_caller = session.verify_pipe(&pipe, Program::Ssh).unwrap();
    let (client, server) = (stream.peer_addr().ok(), stream.local_addr().ok());
    let tcp_caller = session
        .verify_tcp(client, server, Program::Git)
        .unwrap();
    assert_eq!(pipe_caller.identity().pid, peer.0.id());
    assert_eq!(tcp_caller.identity().pid, peer.0.id());
    pipe_caller.recheck(&session, Program::Ssh).unwrap();
    tcp_caller.recheck(&session, Program::Git).unwrap();

    fs::write(&release, "done").unwrap();
    wait_for_windows_confinement_success(&registry, &task_id, dir.path(), "terminal peer revocation");
    // Keep the same peer and connections alive, so refusal proves task
    // revocation rather than a dead process or a disconnected transport.
    assert!(peer.0.try_wait().unwrap().is_none());
    assert!(!job.is_active());
    assert!(registry.local_secret_job(&task_id).is_none());
    assert!(session.verify_pipe(&pipe, Program::Ssh).is_err());
    assert!(session
        .verify_tcp(client, server, Program::Git)
        .is_err());
    assert!(session.verify_session(peer.0.id(), Program::Ssh).is_err());
    assert!(pipe_caller.recheck(&session, Program::Ssh).is_err());
    assert!(tcp_caller.recheck(&session, Program::Git).is_err());
    assert!(peer.0.try_wait().unwrap().is_none());
    wait_for_windows_confinement_job_release(&task, "terminal peer revocation");
}

#[cfg(windows)]
#[test]
fn windows_confinement_strict_still_refuses_sandbox_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let result = registry.spawn_with_shell_in_slot_typed(
        SpawnPlan::Refused {
            code: "sandbox_unavailable",
            message: "Windows strict sandbox is unavailable".into(),
            mismatch_class: None,
        },
        "Write-Output should-not-run",
        super::super::BashShell::Powershell,
        "pwsh.exe".into(),
        "session".into(),
        dir.path().into(),
        HashMap::new(),
        super::super::HardKill::After(Duration::from_secs(30)),
        None,
        dir.path().into(),
        super::super::TaskSlot::Foreground,
        false,
        false,
        Some(dir.path().into()),
        false,
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("sandbox_unavailable"));
}

#[test]
fn local_secret_listener_survives_background_reply_and_revokes_at_terminal_cancel_or_scope_end()
{
    use crate::local_secret::{
        caller::{CallSession, ProcessIdentity},
        helper::Listener,
        refusal::Program,
    };

    for ending in ["terminal", "cancel", "scope"] {
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("release");
        #[cfg(unix)]
        let (shell, binary, command) = (
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            format!(
                "while [ ! -f '{}' ]; do sleep 0.05; done",
                release.display()
            ),
        );
        #[cfg(windows)]
        let (shell, binary, command) = (
            super::super::BashShell::Powershell,
            PathBuf::from("powershell.exe"),
            format!(
                "while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 50 }}",
                release.display()
            ),
        );
        let registry = BgTaskRegistry::default();
        #[cfg(windows)]
        let _call = super::super::secrets::local_call_scope(Some(
            super::tests::local_proxy_test_call(),
        ));
        let id = registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                &command,
                shell,
                binary,
                "helper-lifecycle".into(),
                root.path().into(),
                HashMap::new(),
                super::super::HardKill::After(Duration::from_secs(30)),
                None,
                root.path().into(),
                super::super::TaskSlot::Background { max: 10 },
                true,
                false,
                Some(root.path().into()),
            )
            .unwrap();
        let task = registry.task(&id).unwrap();
        let pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
        let identity = ProcessIdentity::of_pid(pid, Program::Ssh).unwrap();
        #[cfg(unix)]
        let session =
            CallSession::new(identity, unsafe { libc::geteuid() }, Program::Ssh).unwrap();
        #[cfg(windows)]
        let job = registry.local_secret_job(&id).unwrap();
        #[cfg(windows)]
        let session = CallSession::with_job(identity, job.clone(), Program::Ssh).unwrap();
        // Socket paths are limited to 104 bytes on macOS, and a deep default
        // temp folder (hosted CI runners) leaves no room for the helper socket.
        #[cfg(unix)]
        let sockets =
            tempfile::tempdir_in(crate::local_secret::helper::socket_parent()).unwrap();
        #[cfg(unix)]
        let socket_parent = sockets.path();
        #[cfg(windows)]
        let socket_parent = root.path();
        let bind = || {
            Listener::bind(
                socket_parent,
                Program::Ssh,
                Arc::new(|_, _| Ok(())),
                Arc::new(|_| Box::pin(async { Ok(()) })),
            )
            .unwrap()
        };
        let listener = bind();
        listener.arm(session).unwrap();
        let endpoint = listener.endpoint().to_owned();
        registry
            .attach_local_secret_listener(&id, listener)
            .unwrap();
        assert_eq!(
            task.local_secret_listeners
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .len(),
            1
        );
        // The spawn returned its background id, but the task still owns the
        // listener independently of the first reply's stack.
        #[cfg(unix)]
        assert!(endpoint.exists());
        if ending == "cancel" {
            registry.kill(&id, "helper-lifecycle").unwrap();
        } else if ending == "scope" {
            let scope = subc_protocol::scope::ScopeStamp::new(
                subc_protocol::Principal::Reserved {
                    module_id: "helper-owner".into(),
                },
                "helper-lifetime",
                1,
                subc_protocol::scope::ScopeKind::Head,
            )
            .with_owner_authorized(true);
            task.lock_state().unwrap().metadata.scope = Some(scope.clone());
            registry.kill_scope(&scope);
        } else {
            fs::write(&release, b"done").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !registry.is_task_terminal(&id) {
                registry.poll_task(&task).unwrap();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(task.local_secret_listeners.lock().unwrap().is_none());
        #[cfg(unix)]
        assert!(!endpoint.exists());
        #[cfg(windows)]
        {
            let _ = endpoint;
            assert!(!job.is_active());
        }
        let late = bind();
        #[cfg(unix)]
        let late_endpoint = late.endpoint().to_owned();
        assert!(registry.attach_local_secret_listener(&id, late).is_err());
        #[cfg(unix)]
        assert!(!late_endpoint.exists());
    }
}

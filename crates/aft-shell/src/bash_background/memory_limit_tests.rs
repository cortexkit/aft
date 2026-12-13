use super::*;

const ALLOCATOR: &str =
    "bash_background::registry::memory_limit_tests::memory_limit_allocator_child";

#[cfg(unix)]
pub(super) use super::test_support::memory::MEMORY_PRESSURE_COMMAND;

#[test]
fn memory_limit_allocator_child() {
    let Some(mib) = std::env::var("AFT_TEST_ALLOCATE_MIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return;
    };
    #[cfg(windows)]
    let trace = std::env::var_os("AFT_TEST_MEMORY_TRACE_FILE").map(PathBuf::from);
    #[cfg(windows)]
    if let Some(base) = &trace {
        super::super::memory_limit::test_trace::hog_start(base);
    }
    #[cfg(windows)]
    if let Some(ready) = std::env::var_os("AFT_TEST_MEMORY_CHILD_READY") {
        std::fs::write(ready, std::process::id().to_string()).unwrap();
        let release = PathBuf::from(std::env::var_os("AFT_TEST_MEMORY_CHILD_RELEASE").unwrap());
        let deadline = Instant::now() + Duration::from_secs(30);
        while !release.exists() {
            assert!(Instant::now() < deadline, "allocator was not released");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let allocation = vec![0x5a_u8; mib * 1024 * 1024];
    #[cfg(windows)]
    if let Some(base) = &trace {
        super::super::memory_limit::test_trace::hog_allocated(base);
    }
    std::hint::black_box(&allocation);
    std::thread::park_timeout(Duration::from_secs(12));
    std::hint::black_box(&allocation);
}

fn allocate_past_cap(
    pty: bool,
    foreground: bool,
    aggregate: bool,
    require_kernel: bool,
    attach_error: Option<i32>,
) {
    let temp = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let trace_path = temp.path().join("memory-trace");
    #[cfg(windows)]
    let diagnostic = super::super::memory_limit::test_trace::Guard::new(trace_path.clone(), pty);
    #[cfg(target_os = "linux")]
    let attach_fault = attach_error.map(|errno| {
        super::super::memory_limit::AttachFaultGuard::for_thread(
            temp.path().join("denied-cgroup"),
            errno,
        )
    });
    #[cfg(not(target_os = "linux"))]
    let _ = attach_error;
    let registry = BgTaskRegistry::default();
    #[cfg(target_os = "linux")]
    let sampler_available = super::super::memory_limit::sampling_available_for_test();
    let executable = std::env::current_exe().unwrap();
    #[cfg(unix)]
    let command = format!("'{}' --exact {ALLOCATOR} --nocapture", executable.display());
    #[cfg(windows)]
    let command = format!(
        "[IO.File]::WriteAllText('{}', ([string]$PID + ' ' + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())); & '{}' --exact {ALLOCATOR} --nocapture",
        trace_path.with_extension("pwsh").display().to_string().replace('\'', "''"), executable.display()
    );
    #[cfg(unix)]
    let command = if aggregate {
        format!("{command} & {command} & wait")
    } else {
        command
    };
    #[cfg(windows)]
    assert!(!aggregate);
    let mut env = HashMap::from([(
        "AFT_TEST_ALLOCATE_MIB".into(),
        if aggregate { "40" } else { "192" }.into(),
    )]);
    #[cfg(windows)]
    env.insert(
        "AFT_TEST_MEMORY_TRACE_FILE".into(),
        trace_path.display().to_string(),
    );
    for key in ["PATH", "SystemRoot", "WINDIR", "USERPROFILE", "TEMP", "TMP"] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.into(), value);
        }
    }
    #[cfg(unix)]
    let (shell, shell_path) = (super::super::BashShell::Bash, PathBuf::from("/bin/sh"));
    #[cfg(windows)]
    let (shell, shell_path) = (
        super::super::BashShell::Powershell,
        PathBuf::from("pwsh.exe"),
    );
    let timeout = super::super::HardKill::After(Duration::from_secs(10));
    let id = if pty {
        registry
            .spawn_pty_with_shell(
                SpawnPlan::Unsandboxed,
                &command,
                shell,
                shell_path,
                "memory-test".into(),
                temp.path().into(),
                env,
                timeout,
                Some(64),
                temp.path().into(),
                4,
                true,
                false,
                None,
                24,
                80,
            )
            .unwrap()
    } else {
        registry
            .spawn_with_shell_in_slot_typed(
                SpawnPlan::Unsandboxed,
                &command,
                shell,
                shell_path,
                "memory-test".into(),
                temp.path().into(),
                env,
                timeout,
                Some(64),
                temp.path().into(),
                if foreground {
                    super::super::TaskSlot::Foreground
                } else {
                    super::super::TaskSlot::Background { max: 4 }
                },
                true,
                false,
                None,
                false,
            )
            .unwrap()
    };
    #[cfg(target_os = "linux")]
    if let Some(fault) = &attach_fault {
        assert_eq!(
            fault.attempts(),
            1,
            "the injected cgroup attach was not attempted"
        );
        let task = registry.task_for_test(&id).unwrap();
        let state = task.lock_state().unwrap();
        let policy = state.metadata.memory_policy.as_ref().unwrap();
        assert_eq!(policy.mib, 64);
        assert_eq!(
            policy.kind,
            "Linux process-group RSS watcher; kernel memory controller unavailable"
        );
        assert!(policy.cgroup.is_none());
    }
    if require_kernel {
        let kernel = registry
            .task_for_test(&id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .memory_policy
            .as_ref()
            .unwrap()
            .cgroup
            .is_some();
        if !kernel {
            let _ = registry.kill(&id, "memory-test");
            report_memory_runtime_skip(
                "memory_limit_linux_kernel_stops_group",
                "runtime launch downgraded to the RSS watcher",
            );
            return;
        }
    }
    #[cfg(target_os = "linux")]
    if !sampler_available
        && registry
            .task_for_test(&id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .memory_policy
            .as_ref()
            .unwrap()
            .cgroup
            .is_none()
    {
        let _ = registry.kill(&id, "memory-test");
        let thread = std::thread::current();
        report_memory_runtime_skip(
            thread.name().unwrap_or("memory_limit_allocate_past_cap"),
            "neither a kernel controller nor RSS sampling is available",
        );
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry
            .status(&id, "memory-test", None, None, 4096)
            .unwrap();
        #[cfg(windows)]
        {
            diagnostic.observe(&format!(
                "task={id} status={:?} {}",
                snapshot.info.status,
                windows_memory_job_diagnostic(&id)
            ));
        }
        if snapshot.info.status.is_terminal() {
            assert_eq!(snapshot.info.status, BgTaskStatus::Failed, "{snapshot:?}");
            let reason = snapshot.info.status_reason.clone().unwrap_or_default();
            assert!(reason.contains("64 MiB memory cap"), "{reason}");
            assert!(!reason.contains("timeout"), "{reason}");
            let task = registry.task_for_test(&id).unwrap();
            let state = task.lock_state().unwrap();
            let policy = state.metadata.memory_policy.as_ref().unwrap();
            assert_eq!(reason, policy.exceeded_reason());
            println!("enforcement: {}; result: {reason}", policy.kind);
            #[cfg(target_os = "linux")]
            if attach_fault.is_some() {
                assert!(
                    snapshot.output_preview.contains(
                        "Linux process-group RSS watcher; kernel memory controller unavailable"
                    ),
                    "{snapshot:?}"
                );
                assert!(
                    !temp.path().join("denied-cgroup").exists(),
                    "failed cgroup was not removed"
                );
                let persisted = super::super::persistence::read_task(&task.paths.json).unwrap();
                let saved_policy = persisted.memory_policy.unwrap();
                assert!(saved_policy.cgroup.is_none());
                assert_eq!(saved_policy.kind, policy.kind);
            }
            drop(state);
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let completions = registry.pending_completions_for_session("memory-test");
                if let Some(completion) = completions
                    .iter()
                    .find(|completion| completion.task_id == id)
                {
                    assert_eq!(completion.status, BgTaskStatus::Failed);
                    assert_eq!(completion.status_reason.as_deref(), Some(reason.as_str()));
                    assert_eq!(
                        completion.output_preview.lines().next(),
                        Some(reason.as_str())
                    );
                    if !pty {
                        assert!(
                            task.lock_state().unwrap().descendant_sampling_started,
                            "memory stop bypassed the shared survivor check"
                        );
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "no memory-cap completion result");
                std::thread::sleep(Duration::from_millis(25));
            }
            break;
        }
        if Instant::now() >= deadline {
            #[cfg(windows)]
            diagnostic.observe(&format!(
                "phase=test_timeout_before_cleanup task={id} snapshot={snapshot:?} {}",
                windows_memory_job_diagnostic(&id)
            ));
            let _ = registry.kill(&id, "memory-test");
            panic!("memory cap did not stop the command before its timeout");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(windows)]
fn windows_memory_job_diagnostic(id: &str) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::*;
    let name: Vec<u16> = super::super::memory_limit::windows::Job::name(&id)
        .encode_utf16()
        .chain([0])
        .collect();
    let job = unsafe { OpenJobObjectW(0x0004, 0, name.as_ptr()) };
    if job.is_null() {
        return format!("job_query_error={}", std::io::Error::last_os_error());
    }
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    let peak_ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
            std::ptr::null_mut(),
        )
    };
    let mut list = [0usize; 66];
    let list_ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicProcessIdList,
            list.as_mut_ptr().cast(),
            std::mem::size_of_val(&list) as u32,
            std::ptr::null_mut(),
        )
    };
    let count = if list_ok != 0 {
        unsafe {
            (*(list.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST)).NumberOfProcessIdsInList
                as usize
        }
    } else {
        0
    };
    assert!(
        count <= 64,
        "unexpected memory-test process tree size: {count}"
    );
    let pids = if list_ok != 0 {
        unsafe {
            std::slice::from_raw_parts(
                (*(list.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST))
                    .ProcessIdList
                    .as_ptr(),
                count,
            )
        }
    } else {
        &[]
    };
    unsafe {
        CloseHandle(job);
    }
    format!(
        "job_peak_bytes={} limit_bytes={} peak_ok={peak_ok} members={pids:?} list_ok={list_ok}",
        limits.PeakJobMemoryUsed, limits.JobMemoryLimit
    )
}

#[test]
fn memory_limit_stops_background_command() {
    allocate_past_cap(false, false, false, false, None);
}

#[test]
fn memory_limit_stops_foreground_command() {
    allocate_past_cap(false, true, false, false, None);
}

#[test]
fn memory_limit_stops_pty_command() {
    allocate_past_cap(true, false, false, false, None);
}

#[cfg(windows)]
#[test]
fn memory_limit_cmd_waiter_contains_and_kills_powershell_tree() {
    assert_memory_waiter_contains_and_kills_tree(super::super::BashShell::Powershell);
}

#[cfg(windows)]
#[test]
fn memory_limit_job_contains_and_kills_git_bash_tree() {
    const CHILD: &str = "AFT_TEST_GIT_BASH_MEMORY_WAITER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert_memory_waiter_contains_and_kills_tree(super::super::BashShell::Bash);
        return;
    }
    use crate::windows_shell::{shell_candidates_with, WindowsShell};
    let candidates = shell_candidates_with(|name| which::which(name).ok(), || None);
    let Some(WindowsShell::Posix(git_bash)) = candidates.first() else {
        panic!("the Windows memory cap test requires Git Bash: {candidates:?}");
    };
    // Shell discovery is cached per process. Isolate the override so the test
    // exercises the bundled redirector regardless of the host's $SHELL.
    let (_, test_name) = concat!(
        module_path!(),
        "::memory_limit_job_contains_and_kills_git_bash_tree"
    )
    .split_once("::")
    .unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD, "1")
        .env("SHELL", git_bash)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "native Git Bash memory job test failed: {status}"
    );
}

#[cfg(windows)]
fn assert_memory_waiter_contains_and_kills_tree(shell: super::super::BashShell) {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::JobObjects::{IsProcessInJob, OpenJobObjectW};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct Handles(Vec<HANDLE>);
    impl Drop for Handles {
        fn drop(&mut self) {
            for handle in self.0.drain(..) {
                unsafe {
                    CloseHandle(handle);
                }
            }
        }
    }
    struct TaskGuard<'a>(&'a BgTaskRegistry, String);
    impl Drop for TaskGuard<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill(&self.1, "memory-waiter");
        }
    }

    for form in ["foreground", "background", "pty"] {
        let temp = tempfile::tempdir().unwrap();
        let trace_path = temp.path().join("memory-waiter.trace");
        let memory_trace =
            super::super::memory_limit::test_trace::Guard::new(trace_path.clone(), form == "pty");
        let started = Instant::now();
        let mut previous_step = started;
        let mut steps = Vec::new();
        let mut trace_step = |step: &str, detail: &str| {
            let now = Instant::now();
            steps.push((
                step.to_owned(),
                now.duration_since(previous_step).as_millis(),
            ));
            previous_step = now;
            memory_trace.observe(&format!(
                "form={form} elapsed_ms={} steps_ms={steps:?} {detail}",
                now.duration_since(started).as_millis()
            ));
        };
        let registry = BgTaskRegistry::default();
        let shell_ready = temp.path().join("shell-pid");
        let child_ready = temp.path().join("allocator-pid");
        let release = temp.path().join("allocate");
        let quote = |path: &Path| path.display().to_string().replace('\'', "''");
        let test_exe = std::env::current_exe().unwrap();
        let (command, shell_path) = if shell.is_powershell() {
            (
                format!(
                    "[IO.File]::WriteAllText('{}', ([string]$PID + ' at_ms=' + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())); [IO.File]::WriteAllText('{}', [string]$PID); & '{}' --exact {ALLOCATOR} --nocapture",
                    quote(&trace_path.with_extension("pwsh")), quote(&shell_ready), quote(&test_exe),
                ),
                PathBuf::from("pwsh.exe"),
            )
        } else {
            let quote = |path: &Path| {
                format!(
                    "'{}'",
                    path.to_string_lossy()
                        .replace('\\', "/")
                        .replace('\'', "'\\''")
                )
            };
            // MSYS PIDs differ from Win32 PIDs. Keep Bash alive while the
            // allocator blocks so both can be queried by Win32 before release.
            (
                format!(
                    "cat \"/proc/$BASHPID/winpid\" > {}; {} --exact {ALLOCATOR} --nocapture; exit $?",
                    quote(&shell_ready), quote(&test_exe),
                ),
                PathBuf::from(std::env::var_os("SHELL").unwrap()),
            )
        };
        let mut env = HashMap::from([
            ("AFT_TEST_ALLOCATE_MIB".into(), "512".into()),
            (
                "AFT_TEST_MEMORY_TRACE_FILE".into(),
                trace_path.display().to_string(),
            ),
            (
                "AFT_TEST_MEMORY_CHILD_READY".into(),
                child_ready.display().to_string(),
            ),
            (
                "AFT_TEST_MEMORY_CHILD_RELEASE".into(),
                release.display().to_string(),
            ),
        ]);
        for key in ["PATH", "SystemRoot", "WINDIR", "USERPROFILE", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.into(), value);
            }
        }
        let timeout = super::super::HardKill::After(Duration::from_secs(45));
        trace_step("prepare", "");
        let id = if form == "pty" {
            registry
                .spawn_pty_with_shell(
                    SpawnPlan::Unsandboxed,
                    &command,
                    shell,
                    shell_path,
                    "memory-waiter".into(),
                    temp.path().into(),
                    env,
                    timeout,
                    Some(256),
                    temp.path().into(),
                    4,
                    true,
                    false,
                    None,
                    24,
                    80,
                )
                .unwrap()
        } else {
            registry
                .spawn_with_shell_in_slot_typed(
                    SpawnPlan::Unsandboxed,
                    &command,
                    shell,
                    shell_path,
                    "memory-waiter".into(),
                    temp.path().into(),
                    env,
                    timeout,
                    Some(256),
                    temp.path().into(),
                    if form == "foreground" {
                        super::super::TaskSlot::Foreground
                    } else {
                        super::super::TaskSlot::Background { max: 4 }
                    },
                    true,
                    false,
                    None,
                    false,
                )
                .unwrap()
        };
        trace_step("spawn", "");
        let _cleanup = TaskGuard(&registry, id.clone());
        let task = registry.task_for_test(&id).unwrap();
        let root = task.lock_state().unwrap().metadata.child_pid.unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        let read_pid = |path: &Path| -> u32 {
            loop {
                if let Ok(text) = std::fs::read_to_string(path) {
                    if let Ok(pid) = text.trim().parse() {
                        return pid;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "{form}: process did not reach its ready gate: {}; status={:?}; terminal={:?}",
                    path.display(),
                    registry.status(&id, "memory-waiter", None, None, 4096),
                    std::fs::read_to_string(&task.paths.pty)
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let shell_pid = read_pid(&shell_ready);
        trace_step("shell_ready", "");
        let allocator = read_pid(&child_ready);
        trace_step("allocator_ready", "");
        let pids = [root, shell_pid, allocator];
        let name: Vec<u16> = super::super::memory_limit::windows::Job::name(&id)
            .encode_utf16()
            .chain([0])
            .collect();
        const JOB_OBJECT_QUERY_RIGHT: u32 = 0x0004;
        let job = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY_RIGHT, 0, name.as_ptr()) };
        assert!(
            !job.is_null(),
            "open memory job: {}",
            std::io::Error::last_os_error()
        );
        let mut handles = Handles(vec![job]);
        for pid in pids {
            const SYNCHRONIZE_RIGHT: u32 = 0x0010_0000;
            let process = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_RIGHT,
                    0,
                    pid,
                )
            };
            assert!(
                !process.is_null(),
                "open PID {pid}: {}",
                std::io::Error::last_os_error()
            );
            handles.0.push(process);
            let mut included = 0;
            assert_ne!(unsafe { IsProcessInJob(process, job, &mut included) }, 0);
            assert_ne!(
                included, 0,
                "{form}: PID {pid} escaped the task's memory job"
            );
        }
        let mut image = [0u16; 1024];
        let mut length = image.len() as u32;
        assert_ne!(
            unsafe { QueryFullProcessImageNameW(handles.0[1], 0, image.as_mut_ptr(), &mut length) },
            0
        );
        // Piped Git Bash starts suspended and directly joins the job. The
        // other forms still use a cmd.exe waiter for gating or exit recording.
        let expected = if form != "pty" && !shell.is_powershell() {
            "\\bash.exe"
        } else {
            "\\cmd.exe"
        };
        let image = String::from_utf16_lossy(&image[..length as usize]);
        assert!(
            image.to_ascii_lowercase().ends_with(expected),
            "{form}: expected {expected} as memory job root, got {image}"
        );
        trace_step("membership_verified", "");
        std::fs::write(&release, b"allocate").unwrap();
        trace_step("release", "");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot = registry
                .status(&id, "memory-waiter", None, None, 4096)
                .unwrap();
            if snapshot.info.status.is_terminal() {
                assert_eq!(snapshot.info.status, BgTaskStatus::Failed, "{snapshot:?}");
                let reason = snapshot.info.status_reason.unwrap_or_default();
                assert!(
                    reason.contains("256 MiB memory cap")
                        && reason.contains("Windows job-object memory limit"),
                    "{reason}"
                );
                assert!(!reason.contains("timeout"), "{reason}");
                trace_step("terminal", "");
                break;
            }
            let before_deadline = Instant::now() < deadline;
            if !before_deadline {
                let membership = pids
                    .iter()
                    .zip(&handles.0[1..])
                    .map(|(pid, process)| {
                        let mut included = 0;
                        let queried = unsafe { IsProcessInJob(*process, job, &mut included) };
                        let wait = unsafe { WaitForSingleObject(*process, 0) };
                        format!("pid={pid},in_job={included},query_ok={queried},wait={wait}")
                    })
                    .collect::<Vec<_>>();
                trace_step(
                    "cap_wait_timed_out",
                    &format!(
                        "status={:?} current_membership={membership:?} {}",
                        snapshot.info.status,
                        windows_memory_job_diagnostic(&id)
                    ),
                );
            }
            assert!(
                before_deadline,
                "{form}: memory cap did not stop the process tree"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        // A job-object kill ends the tree at once, but a loaded hosted runner can
        // take seconds to tear processes down, so this positive wait is long. A
        // process that really escaped the job still fails, with its membership.
        for (pid, process) in pids.iter().zip(&handles.0[1..]) {
            let wait = unsafe { WaitForSingleObject(*process, 30_000) };
            if wait != WAIT_OBJECT_0 {
                let mut included = 0;
                let queried = unsafe { IsProcessInJob(*process, job, &mut included) };
                panic!(
                    "{form}: a capped process survived: pid={pid} wait={wait} in_job={included} \
                     query_ok={queried} {}",
                    windows_memory_job_diagnostic(&id)
                );
            }
        }
        trace_step("descendants_exited", "");
    }
}

#[cfg(windows)]
#[test]
fn memory_limit_pty_job_kill_finishes_before_conpty_eof() {
    struct KillSlot(Arc<BgTask>);
    impl Drop for KillSlot {
        fn drop(&mut self) {
            self.0.timeout_kill_queued.store(false, Ordering::SeqCst);
        }
    }

    for keep_marker in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let trace_path = temp.path().join("held-console.trace");
        let memory_trace =
            super::super::memory_limit::test_trace::Guard::new(trace_path.clone(), true);
        let registry = BgTaskRegistry::default();
        let ready = temp.path().join("allocator-ready");
        let release = temp.path().join("allocate");
        let quote = |path: &Path| path.display().to_string().replace('\'', "''");
        let command = format!(
            "[IO.File]::WriteAllText('{}', [string]$PID); try {{ & '{}' --exact {ALLOCATOR} --nocapture }} finally {{ Start-Sleep -Seconds 60 }}",
            quote(&trace_path.with_extension("pwsh")),
            quote(&std::env::current_exe().unwrap())
        );
        let env = HashMap::from([
            ("AFT_TEST_ALLOCATE_MIB".into(), "512".into()),
            (
                "AFT_TEST_MEMORY_TRACE_FILE".into(),
                trace_path.display().to_string(),
            ),
            (
                "AFT_TEST_MEMORY_CHILD_READY".into(),
                ready.display().to_string(),
            ),
            (
                "AFT_TEST_MEMORY_CHILD_RELEASE".into(),
                release.display().to_string(),
            ),
        ]);
        let id = registry
            .spawn_pty_with_shell(
                SpawnPlan::Unsandboxed,
                &command,
                super::super::BashShell::Powershell,
                "pwsh.exe".into(),
                "memory-held".into(),
                temp.path().into(),
                env,
                super::super::HardKill::After(Duration::from_secs(45)),
                Some(256),
                temp.path().into(),
                4,
                true,
                false,
                None,
                24,
                80,
            )
            .unwrap();
        let task = registry.task_for_test(&id).unwrap();
        let root = task.lock_state().unwrap().metadata.child_pid.unwrap();
        // Reserve the stop-worker slot until job termination and marker publication finish.
        task.timeout_kill_queued.store(true, Ordering::SeqCst);
        let _kill_slot = KillSlot(task.clone());
        // Keep the real pseudoconsole open independently of the task runtime.
        let (held_master, exited, reader_done) = {
            let mut state = task.lock_state().unwrap();
            let TaskRuntime::Pty(Some(pty)) = &mut state.runtime else {
                panic!("expected a PTY runtime");
            };
            (
                pty.master.take(),
                pty.exit_observed.clone(),
                pty.reader_done.clone(),
            )
        };
        assert!(held_master.is_some());
        let setup_deadline = Instant::now() + Duration::from_secs(25);
        while !ready.exists() {
            assert!(
                Instant::now() < setup_deadline,
                "allocator did not become ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(&release, b"allocate").unwrap();
        let reason = loop {
            if let Some(reason) = registry.memory_limit_exceeded(&task) {
                break reason;
            }
            assert!(
                Instant::now() < setup_deadline,
                "job did not exceed its cap"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            reason.contains("Windows job-object memory limit"),
            "{reason}"
        );
        assert!(is_process_alive(root), "waiter exited before the job kill");
        registry
            .inner
            .memory_monitors
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .terminate();
        while !exited.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < setup_deadline,
                "killed waiter was not reaped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(read_exit_marker(&task.paths).unwrap().is_some());
        let job_state = windows_memory_job_diagnostic(&id);
        assert!(
            job_state.contains("members=[]") && job_state.contains("list_ok=1"),
            "job still has live members: {job_state}"
        );
        assert!(
            std::fs::read_to_string(trace_path.with_extension("kill"))
                .unwrap()
                .contains("job_kill_result Ok(())"),
            "Job Object termination was not successful"
        );
        if !keep_marker {
            std::fs::remove_file(&task.paths.exit).unwrap();
        }
        assert!(!reader_done.load(Ordering::SeqCst));
        memory_trace.observe(&format!(
            "job_killed keep_marker={keep_marker} reader_done=false"
        ));

        // Handle the memory stop only after the waiter has written its exit marker.
        let (published, release_accounting) =
            install_kill_signal_gate_for_test(&format!("{id}:terminal-published"));
        let kill_registry = registry.clone();
        let kill_task = task.clone();
        let killer = std::thread::spawn(move || kill_registry.kill_for_memory(&kill_task, reason));
        published
            .recv_timeout(Duration::from_secs(30))
            .expect("job-killed PTY did not publish terminal state while ConPTY was held open");
        // A later accounting pass must not be needed to repair a terminal snapshot.
        let snapshot = task.snapshot(4096);
        assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
        assert_eq!(snapshot.exit_code, Some(137));
        assert!(snapshot
            .info
            .status_reason
            .as_deref()
            .unwrap_or_default()
            .contains("Windows job-object memory limit"));
        assert!(!reader_done.load(Ordering::SeqCst));
        release_accounting.send(()).unwrap();
        killer.join().unwrap();
        drop(held_master);
    }
}

#[cfg(unix)]
#[test]
fn memory_limit_counts_children_as_one_group() {
    allocate_past_cap(false, false, true, false, None);
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_linux_kernel_stops_group() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut probe =
        super::super::memory_limit::Monitor::prepare(512, &format!("probe-{}", random_slug()))
            .unwrap();
    let mut child = Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["-c", "read -r ready"])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    probe.attach(child.id()).unwrap();
    let kernel_available = probe.policy.cgroup.is_some();
    drop(child.stdin.take());
    let _ = child.wait();
    drop(probe);
    if !kernel_available {
        report_memory_runtime_skip(
            "memory_limit_linux_kernel_stops_group",
            "create-and-attach probe has no usable delegated cgroup or systemd scope",
        );
        return;
    }
    allocate_past_cap(false, false, true, true, None);
}

pub(super) use super::test_support::memory::report_memory_runtime_skip;

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_attach_eperm_foreground_enforces_watcher_cap() {
    allocate_past_cap(false, true, false, false, Some(libc::EPERM));
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_attach_eperm_background_enforces_watcher_cap() {
    allocate_past_cap(false, false, false, false, Some(libc::EPERM));
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_attach_eperm_pty_enforces_watcher_cap() {
    allocate_past_cap(true, false, false, false, Some(libc::EPERM));
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_other_attach_errors_enforce_watcher_cap() {
    for errno in [libc::EACCES, libc::EROFS, libc::ENOENT, libc::EBUSY] {
        allocate_past_cap(false, true, false, false, Some(errno));
    }
}

#[test]
fn memory_limit_report_is_not_a_timeout() {
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "test enforcement".into(),
        cgroup: None,
    };
    assert_eq!(
        policy.exceeded_reason(),
        "Command stopped: exceeded the 64 MiB memory cap (test enforcement)."
    );
}

#[test]
fn memory_limit_note_is_kept_for_non_success() {
    let mut metadata = super::super::persistence::terminal_task_metadata_for_test(None);
    metadata.memory_policy = Some(super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "test enforcement".into(),
        cgroup: None,
    });
    for (status, exit_code) in [
        (BgTaskStatus::Failed, Some(1)),
        (BgTaskStatus::Killed, Some(137)),
        (BgTaskStatus::TimedOut, Some(124)),
        (BgTaskStatus::FateUnknown, None),
    ] {
        metadata.mark_terminal(status, exit_code, None);
        assert_eq!(
            rendered_execution_note(&metadata).as_deref(),
            Some("Memory cap: 64 MiB (test enforcement)."),
            "{:?}",
            metadata.status
        );
    }
}

#[test]
fn memory_limit_quick_piped_success_keeps_exit_zero() {
    let temp = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry
        .inner
        .watchdog_started
        .store(true, Ordering::SeqCst);
    let mut env = HashMap::new();
    for key in ["PATH", "SystemRoot", "WINDIR", "USERPROFILE", "TEMP", "TMP"] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.into(), value);
        }
    }
    #[cfg(unix)]
    let (shell, shell_path) = (super::super::BashShell::Bash, PathBuf::from("/bin/sh"));
    #[cfg(windows)]
    let (shell, shell_path) = (
        super::super::BashShell::Powershell,
        PathBuf::from("pwsh.exe"),
    );
    #[cfg(unix)]
    let command = "exit 0";
    // An explicit exit in Invoke-Expression ends the wrapper before it records
    // the exit code. Use a normal zero-return command to isolate job accounting.
    #[cfg(windows)]
    let command = "[Console]::Write('ok')";
    let id = registry
        .spawn_with_shell(
            SpawnPlan::Unsandboxed,
            command,
            shell,
            shell_path,
            "quick-success".into(),
            temp.path().into(),
            env,
            super::super::HardKill::After(Duration::from_secs(5)),
            Some(512),
            temp.path().into(),
            4,
            true,
            false,
            None,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry
            .status(&id, "quick-success", None, None, 4096)
            .unwrap();
        if snapshot.info.status.is_terminal() {
            assert_eq!(
                snapshot.info.status,
                BgTaskStatus::Completed,
                "{snapshot:?}"
            );
            assert_eq!(snapshot.exit_code, Some(0), "{snapshot:?}");
            assert!(snapshot.info.status_reason.is_none(), "{snapshot:?}");
            let task = registry.task_for_test(&id).unwrap();
            assert!(task.lock_state().unwrap().metadata.memory_policy.is_some());
            assert!(
                !snapshot.output_preview.contains("Memory cap:"),
                "{snapshot:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "successful piped task did not complete"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn memory_limit_fast_successful_pty_keeps_exit_zero() {
    let temp = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    // Observe the completed child before the first memory scan, without a timer race.
    registry
        .inner
        .watchdog_started
        .store(true, Ordering::SeqCst);
    let id = registry
        .spawn_pty_with_shell(
            SpawnPlan::Unsandboxed,
            "exit 0",
            super::super::BashShell::Bash,
            PathBuf::from("/bin/sh"),
            "quick-success".into(),
            temp.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(5)),
            Some(64),
            temp.path().into(),
            4,
            true,
            false,
            None,
            24,
            80,
        )
        .unwrap();
    let task = registry.task_for_test(&id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let exited = task.lock_state().is_ok_and(|state| {
            matches!(&state.runtime,
            TaskRuntime::Pty(Some(pty)) if pty.exit_observed.load(Ordering::SeqCst))
        });
        if exited && task.terminal_reader_done.load(Ordering::SeqCst) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "successful PTY child did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Model a reaped PTY whose process identity was cleared before completion is consumed.
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.child_pid = None;
        state.metadata.pgid = None;
    }
    loop {
        let snapshot = registry
            .status(&id, "quick-success", None, None, 4096)
            .unwrap();
        if snapshot.info.status.is_terminal() {
            assert_eq!(
                snapshot.info.status,
                BgTaskStatus::Completed,
                "{snapshot:?}"
            );
            assert_eq!(snapshot.exit_code, Some(0), "{snapshot:?}");
            assert!(snapshot.info.status_reason.is_none(), "{snapshot:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "successful PTY task did not complete"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn memory_limit_terminal_accounting_failure_still_samples_and_notifies() {
    let temp = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &temp, "allocate", "", "", false);
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "test enforcement".into(),
        cgroup: None,
    };
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.memory_policy = Some(policy.clone());
        state.metadata.completion_delivered = false;
    }
    let mut monitor = super::super::memory_limit::Monitor::recover(policy.clone(), &id)
        .unwrap()
        .unwrap();
    monitor.force_exceeded_for_test();
    registry
        .inner
        .memory_monitors
        .lock()
        .unwrap()
        .insert(id, monitor);
    registry.inner.completions.lock().unwrap().clear();
    task.terminal_notification.lock().unwrap().routed = false;

    // An unwritable metadata destination must not suppress an observed terminal result.
    let original_metadata = std::fs::read(&task.paths.json).unwrap();
    std::fs::remove_file(&task.paths.json).unwrap();
    std::fs::create_dir(&task.paths.json).unwrap();
    let result = registry.post_terminal_transition(&task, false);
    assert!(
        result.is_ok(),
        "memory settlement blocked publication: {result:?}"
    );
    assert!(task.terminal_persist_dirty.load(Ordering::SeqCst));
    assert!(task.lock_state().unwrap().descendant_sampling_started);
    let completions = registry.pending_completions_for_session("session");
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, BgTaskStatus::Failed);
    assert_eq!(
        completions[0].status_reason.as_deref(),
        Some(policy.exceeded_reason().as_str())
    );

    std::fs::remove_dir(&task.paths.json).unwrap();
    std::fs::write(&task.paths.json, original_metadata).unwrap();
    registry.retry_terminal_persist(&task).unwrap();
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));
    let persisted = super::super::persistence::read_task(&task.paths.json).unwrap();
    assert_eq!(persisted.status, BgTaskStatus::Failed);
    assert_eq!(persisted.status_reason, Some(policy.exceeded_reason()));
}

#[cfg(target_os = "linux")]
fn systemd_memory_policy(cgroup: PathBuf) -> super::super::memory_limit::MemoryPolicy {
    super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "Linux cgroup v2 memory.max".into(),
        cgroup: Some(cgroup),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_systemd_records_payload_oom_before_stopping_holder() {
    use super::super::memory_limit::{setup_systemd_payload, Monitor};
    use std::process::{Command, Stdio};

    let temp = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &temp, "allocate", "", "", false);
    let observed = temp.path().join("metadata-when-holder-stopped.json");
    let helper = Command::new("/bin/sh")
        .args(["-c", "read -r ready; exec /bin/cp \"$1\" \"$2\"", "holder"])
        .arg(&task.paths.json)
        .arg(&observed)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let helper_pid = helper.id();
    let scope = temp.path().join("run-holder.scope");
    let holder = scope.join("holder");
    fs::create_dir(&scope).unwrap();
    fs::write(scope.join("memory.events"), "oom_kill 0\n").unwrap();
    let payload = setup_systemd_payload(
        &scope,
        helper_pid,
        64,
        |path| {
            fs::create_dir(path)?;
            fs::write(path.join("cgroup.procs"), "")?;
            fs::write(path.join("cgroup.kill"), "0")
        },
        |path, value| {
            if path == scope.join("cgroup.subtree_control") {
                assert_eq!(
                    fs::read_to_string(holder.join("cgroup.procs")).unwrap(),
                    helper_pid.to_string()
                );
                assert_eq!(value, "+memory");
                assert!(!scope.join("payload").exists());
            }
            fs::write(path, value)
        },
    )
    .unwrap();
    assert_eq!(payload, scope.join("payload"));
    assert_eq!(
        fs::read_to_string(scope.join("cgroup.subtree_control")).unwrap(),
        "+memory"
    );
    assert_eq!(
        fs::read_to_string(payload.join("memory.max")).unwrap(),
        "67108864"
    );
    assert_eq!(
        fs::read_to_string(payload.join("memory.oom.group")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(payload.join("memory.swap.max")).unwrap(),
        "0"
    );
    assert!(!scope.join("memory.max").exists());
    assert!(!holder.join("memory.max").exists());

    let policy = systemd_memory_policy(payload.clone());
    let metadata = {
        let mut state = task.lock_state().unwrap();
        state
            .metadata
            .mark_terminal(BgTaskStatus::Failed, Some(137), None);
        state.metadata.memory_policy = Some(policy.clone());
        state.metadata.clone()
    };
    registry.persist_task(&task.paths, &metadata).unwrap();
    let mut monitor = Monitor::recover(policy.clone(), &id).unwrap().unwrap();
    monitor.set_holder_for_test(helper);
    monitor.attach(12345).unwrap();
    assert_eq!(
        fs::read_to_string(payload.join("cgroup.procs")).unwrap(),
        "12345"
    );
    assert!(!observed.exists(), "holder stopped at attach");
    registry
        .inner
        .memory_monitors
        .lock()
        .unwrap()
        .insert(id, monitor);

    fs::write(payload.join("memory.events"), "oom_kill 1\n").unwrap();
    registry.settle_memory_accounting(&task).unwrap();
    let recorded = super::super::persistence::read_task(&observed).unwrap();
    assert_eq!(recorded.status, BgTaskStatus::Failed);
    assert_eq!(recorded.exit_code, Some(137));
    assert_eq!(recorded.status_reason, Some(policy.exceeded_reason()));
    assert_eq!(fs::read_to_string(holder.join("cgroup.kill")).unwrap(), "0");
}

#[cfg(target_os = "linux")]
#[test]
fn memory_limit_systemd_replay_reads_payload_or_warns_on_missing_accounting() {
    for (scope_exists, oom_recorded, has_exit_marker) in [
        (true, true, true),
        (true, true, false),
        (false, false, true),
        (true, false, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let paths =
            super::super::persistence::task_paths(temp.path(), "session", &random_slug()).unwrap();
        fs::create_dir_all(&paths.io_dir).unwrap();
        let payload = temp.path().join("run-replay.scope/payload");
        if scope_exists {
            fs::create_dir_all(&payload).unwrap();
        }
        if oom_recorded {
            fs::write(payload.join("memory.events"), "oom_kill 1\n").unwrap();
        }
        let policy = systemd_memory_policy(payload.clone());
        let mut metadata = PersistedTask::starting(
            paths.task_id.clone(),
            "session".into(),
            "allocate".into(),
            temp.path().into(),
            None,
            None,
            true,
            false,
        );
        metadata.mark_running(u32::MAX, i32::MAX);
        metadata.memory_policy = Some(policy.clone());
        super::super::persistence::write_task(&paths.json, &metadata).unwrap();
        if has_exit_marker {
            fs::write(&paths.exit, "137").unwrap();
        }

        let restarted = BgTaskRegistry::default();
        let (replayed, logs) = crate::logging::capture_log_lines(|| {
            restarted.rehydrate_resolved_task_with_process_probe(
                metadata,
                paths.clone(),
                "session",
                |_| false,
            )
        });
        replayed.unwrap();
        let recorded = super::super::persistence::read_task(&paths.json).unwrap();
        assert_eq!(recorded.status, BgTaskStatus::Failed);
        assert_eq!(recorded.exit_code, Some(137));
        assert_eq!(
            recorded.status_reason,
            oom_recorded.then(|| policy.exceeded_reason())
        );
        assert_eq!(payload.exists(), scope_exists);
        assert_eq!(
            read_exit_marker(&paths).unwrap(),
            Some(ExitMarker::Code(137))
        );
        let warnings: Vec<_> = logs
            .iter()
            .filter(|line| line.contains("could not read memory-cap accounting"))
            .collect();
        assert_eq!(warnings.len(), usize::from(!oom_recorded), "{logs:?}");
        if let Some(line) = warnings.first() {
            assert!(line.contains(&paths.task_id), "{line}");
            assert!(
                line.contains(payload.join("memory.events").to_str().unwrap()),
                "{line}"
            );
        }
    }
}

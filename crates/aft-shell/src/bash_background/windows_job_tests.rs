use super::super::memory_limit::windows::{HandoffTest, HANDOFF_TEST};
use super::super::persistence::{create_task_layout, read_task};
use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const SESSION: &str = "windows-job";
const SYNCHRONIZE: u32 = 0x0010_0000;
// A job can report zero active processes before a terminated process handle is signaled.
const PROCESS_EXIT_WAIT_MS: u32 = 10_000;
const STOP_PHASE: &str = "AFT_TEST_WINDOWS_PIPED_STOP_PHASE";

struct Process(OwnedHandle);

impl Process {
    fn open(pid: u32) -> Self {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
                0,
                pid,
            )
        };
        assert!(
            !handle.is_null(),
            "open PID {pid}: {}",
            std::io::Error::last_os_error()
        );
        Self(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    fn wait(&self, ms: u32) -> u32 {
        unsafe { WaitForSingleObject(self.raw(), ms) }
    }

    fn assert_sleep(&self) {
        let mut path = [0; 1024];
        let mut len = path.len() as u32;
        assert_ne!(
            unsafe { QueryFullProcessImageNameW(self.raw(), 0, path.as_mut_ptr(), &mut len) },
            0
        );
        let path = String::from_utf16_lossy(&path[..len as usize]);
        assert!(
            path.to_lowercase().ends_with("\\sleep.exe"),
            "not the exec'd sleep: {path}"
        );
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { TerminateProcess(self.raw(), 1) };
    }
}

fn spawn(registry: &BgTaskRegistry, dir: &Path, command: &str, pty: bool) -> String {
    spawn_with_memory(registry, dir, command, pty, None, HashMap::new()).unwrap()
}

fn spawn_with_memory(
    registry: &BgTaskRegistry,
    dir: &Path,
    command: &str,
    pty: bool,
    memory_mib: Option<u64>,
    env: HashMap<String, String>,
) -> Result<String, String> {
    let shell = super::super::BashShell::Bash;
    let shell_path = super::super::resolve_shell_path(pty, shell).unwrap();
    let timeout = super::super::HardKill::After(Duration::from_secs(60));
    if pty {
        registry.spawn_pty_with_shell(
            SpawnPlan::Unsandboxed,
            command,
            shell,
            shell_path,
            SESSION.into(),
            dir.into(),
            env,
            timeout,
            memory_mib,
            dir.join("tasks"),
            4,
            false,
            false,
            None,
            24,
            80,
        )
    } else {
        registry.spawn_with_shell(
            SpawnPlan::Unsandboxed,
            command,
            shell,
            shell_path,
            SESSION.into(),
            dir.into(),
            env,
            timeout,
            memory_mib,
            dir.join("tasks"),
            4,
            false,
            false,
            None,
        )
    }
}

fn wait_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "no Win32 PID in {path:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn windows_commands_and_their_children_give_way_only_at_low_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
    };
    // SAFETY: `GetPriorityClass` only reads from an open process handle.
    let own = || unsafe { GetPriorityClass(GetCurrentProcess()) };
    let before = own();
    let registry = BgTaskRegistry::default();
    let mut config = crate::config::Config::default();
    let command = "powershell -NoProfile -Command '(Get-Process -Id $PID).PriorityClass' \
        > child.tmp; mv child.tmp child-priority; \
        while [ ! -f release ]; do sleep 0.1; done";
    for pty in [false, true] {
        for give_way in [true, false, true] {
            let dir = tempfile::tempdir().unwrap();
            config.bash.priority = if give_way {
                crate::config::CommandPriority::Low
            } else {
                crate::config::CommandPriority::Normal
            };
            let mut env = HashMap::new();
            crate::agent_child_env::inject(&config, dir.path(), &mut env, None).unwrap();
            let id = spawn_with_memory(&registry, dir.path(), command, pty, None, env).unwrap();
            let task = registry.task(&id).unwrap();
            let pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
            let process = Process::open(pid);
            let class = unsafe { GetPriorityClass(process.raw()) };
            assert_eq!(
                class == BELOW_NORMAL_PRIORITY_CLASS,
                give_way,
                "pty={pty} give_way={give_way}: class {class:#x}"
            );
            let child = dir.path().join("child-priority");
            let deadline = Instant::now() + Duration::from_secs(60);
            while !child.exists() {
                assert!(Instant::now() < deadline, "the child reported no priority");
                std::thread::sleep(Duration::from_millis(25));
            }
            let child = std::fs::read_to_string(child).unwrap();
            assert_eq!(
                child.trim() == "BelowNormal",
                give_way,
                "pty={pty} give_way={give_way}: child {child:?}"
            );
            registry.kill(&id, SESSION).unwrap();
        }
    }
    assert_eq!(own(), before, "AFT keeps its own priority");
}

const DESCENDANT: &str = "sleep 50 </dev/null >/dev/null 2>&1 & child=$!; \
    sleep 0.3; cat \"/proc/$child/winpid\" > child.tmp; mv child.tmp child-pid";

#[test]
fn windows_job_scope_kill_reaches_descendant_that_outlived_taskkill_root() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let scope = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        "windows-job-scope",
        1,
        subc_protocol::scope::ScopeKind::Worker,
    );
    // Keep the launcher alive long enough to acquire its process handle, then
    // let the command exit normally while the disowned process stays alive.
    let command =
        format!("{DESCENDANT}; while [ ! -f release ]; do sleep 0.1; done; disown \"$child\"");
    let task_id = with_scope_spawn(Some(scope.clone()), || {
        spawn(&registry, dir.path(), &command, false)
    });
    let task = registry.task(&task_id).unwrap();
    let root_pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
    let root = Process::open(root_pid);
    let sleep = Process::open(wait_pid(&dir.path().join("child-pid")));
    sleep.assert_sleep();
    std::fs::write(dir.path().join("release"), b"").unwrap();
    assert_eq!(root.wait(15_000), WAIT_OBJECT_0, "launcher did not exit");
    registry.poll_task(&task).unwrap();
    assert!(task.is_terminal(), "command did not finish");
    let job = task
        .windows_job
        .as_ref()
        .expect("launcher was not placed in a job");
    assert!(
        job.active_processes().unwrap() > 0,
        "the job lost its live descendant"
    );

    // Red control: the previous implementation's taskkill cannot see a
    // descendant once the wrapper and intermediate Bash processes have gone.
    let _ = terminate_pid(root_pid);
    assert_eq!(sleep.wait(0), WAIT_TIMEOUT, "taskkill reached the orphan");
    registry.kill_scope(&scope);
    assert_eq!(
        sleep.wait(PROCESS_EXIT_WAIT_MS),
        WAIT_OBJECT_0,
        "scope kill left the Git Bash child alive"
    );
}

#[test]
fn windows_job_pty_kill_waits_for_git_bash_descendant() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let command = format!("{DESCENDANT}; wait \"$child\"");
    let id = spawn(&registry, dir.path(), &command, true);
    let sleep = Process::open(wait_pid(&dir.path().join("child-pid")));
    sleep.assert_sleep();
    assert_eq!(sleep.wait(0), WAIT_TIMEOUT);
    let task = registry.task(&id).unwrap();
    let job = task
        .windows_job
        .as_ref()
        .expect("PTY was not placed in a job");
    let killed = registry.kill(&id, SESSION).unwrap();
    assert_eq!(killed.info.status, BgTaskStatus::Killed);
    assert_eq!(job.active_processes().unwrap(), 0);
    assert_eq!(
        sleep.wait(PROCESS_EXIT_WAIT_MS),
        WAIT_OBJECT_0,
        "PTY job kill left the Git Bash child alive"
    );
}

#[test]
fn windows_job_assignment_refusal_releases_command_for_taskkill_fallback() {
    use super::super::memory_limit::windows::REFUSE_ASSIGNMENT;
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    // Let the PID-file helpers finish before asking taskkill to walk the tree.
    // A loop spawning short-lived sleeps can lose one between enumeration and
    // termination, so it doesn't reliably exercise a successful taskkill.
    let command = format!("{DESCENDANT}; printf ready > ready; wait \"$child\"");
    REFUSE_ASSIGNMENT.with(|refuse| refuse.set(true));
    let id = spawn(&registry, dir.path(), &command, false);
    REFUSE_ASSIGNMENT.with(|refuse| refuse.set(false));
    let task = registry.task(&id).unwrap();
    assert!(task.windows_job.is_none());
    let root = Process::open(task.lock_state().unwrap().metadata.child_pid.unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while !dir.path().join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "refused assignment did not release Git Bash"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let sleep = Process::open(wait_pid(&dir.path().join("child-pid")));
    sleep.assert_sleep();
    let killed = registry.kill(&id, SESSION).unwrap();
    let root_exited = root.wait(PROCESS_EXIT_WAIT_MS);
    // Also let any child missed by taskkill stop without waiting for the watchdog.
    std::fs::write(dir.path().join("release"), b"").unwrap();
    assert_eq!(root_exited, WAIT_OBJECT_0);
    // Without a Job Object, Windows can't confirm the whole tree stopped.
    assert_eq!(
        killed.info.status,
        BgTaskStatus::FateUnknown,
        "taskkill fallback: {:?}",
        killed.info.status_reason
    );
    let note = "killed; Windows did not confirm that every process the command started has stopped, so some may still be running";
    assert_eq!(killed.info.status_reason.as_deref(), Some(note));
    assert_eq!(killed.kill_state_warning.as_deref(), Some(note));
}

#[test]
fn windows_job_starter_fallback_refuses_capped_and_runs_uncapped_git_bash() {
    for (env, expected_refusal, command) in [
        (
            // The cmd.exe starter cannot preserve an explicitly empty PROMPT. Direct Bash can.
            HashMap::from([("PROMPT".into(), String::new())]),
            "The command did not run: AFT can't start Git Bash with a memory limit here, because its cmd.exe starter is missing or can't keep the working folder or the arguments.",
            "printf ready > ran",
        ),
        (
            HashMap::from([("AFT_LONG_PTY_ENV".into(), "x".repeat(8192))]),
            "The command did not run: AFT can't apply the memory limit here, because its cmd.exe starter can't keep the command's PATH.",
            "test \"${#AFT_LONG_PTY_ENV}\" -eq 8192 && printf ready > ran",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let capped_marker = dir.path().join("capped-ran");
        let marker = dir.path().join("ran");
        let result = spawn_with_memory(
            &registry,
            dir.path(),
            "printf ready > capped-ran",
            true,
            Some(256),
            env.clone(),
        );
        assert_eq!(result.unwrap_err(), expected_refusal);

        let id = spawn_with_memory(&registry, dir.path(), command, true, None, env)
            .expect("uncapped task should start without the waiter");
        assert!(registry.task(&id).unwrap().windows_job.is_none());
        let deadline = Instant::now() + Duration::from_secs(15);
        while std::fs::read(&marker).as_deref().ok() != Some(b"ready") {
            assert!(
                Instant::now() < deadline,
                "uncapped PTY payload did not run"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!capped_marker.exists(), "capped PTY payload ran");
    }
}

#[test]
fn windows_job_assignment_refusal_does_not_release_capped_command() {
    use super::super::memory_limit::windows::REFUSE_ASSIGNMENT;
    for pty in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        REFUSE_ASSIGNMENT.with(|refuse| refuse.set(true));
        let result = spawn_with_memory(
            &registry,
            dir.path(),
            "printf ready > ran",
            pty,
            Some(256),
            HashMap::new(),
        );
        REFUSE_ASSIGNMENT.with(|refuse| refuse.set(false));
        assert_eq!(
            result.unwrap_err(),
            "The command did not run: AFT can't apply the memory limit here, because Windows refused to set up the process group that enforces it.",
            "pty={pty}"
        );
        assert!(
            !dir.path().join("ran").exists(),
            "capped payload ran (pty={pty})"
        );
    }
}

thread_local! {
    static HANDOFF_ROOT: std::cell::RefCell<Option<Process>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn pause_piped_launch(phase: &str, paths: &TaskPaths, child: &Child) {
    if phase == "before-handoff" {
        match HANDOFF_TEST.get() {
            Some(HandoffTest::ExitFirst) => assert_eq!(
                unsafe { WaitForSingleObject(child.as_raw_handle(), PROCESS_EXIT_WAIT_MS) },
                WAIT_OBJECT_0,
                "the fast child must exit before handoff"
            ),
            Some(HandoffTest::RefuseLive) => {
                let root = Process::open(child.id());
                assert_eq!(root.wait(0), WAIT_TIMEOUT);
                HANDOFF_ROOT.with_borrow_mut(|slot| *slot = Some(root));
            }
            None => {}
        }
    }
    if std::env::var(STOP_PHASE).as_deref() == Ok(phase) {
        std::fs::write(paths.dir.join("paused"), child.id().to_string()).unwrap();
        // The parent kills this test process while it still owns the job.
        std::thread::sleep(Duration::from_secs(60));
        panic!("the test did not interrupt the launcher at {phase}");
    }
}

#[test]
fn windows_job_piped_handoff_preserves_fast_exit_status_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    HANDOFF_TEST.set(Some(HandoffTest::ExitFirst));
    let result = spawn_with_memory(
        &registry,
        dir.path(),
        "printf READY-BEFORE-HANDOFF; exit 42",
        false,
        Some(256),
        HashMap::new(),
    );
    HANDOFF_TEST.set(None);
    let id = result.expect("a root exiting during handoff still launched");
    let done = registry.status(&id, SESSION, None, None, 8192).unwrap();
    assert_eq!(done.exit_code, Some(42), "{done:?}");
    assert!(
        done.output_preview.contains("READY-BEFORE-HANDOFF"),
        "{done:?}"
    );
    assert!(!done.output_preview.contains("spawn aborted"), "{done:?}");
}

#[test]
fn windows_job_piped_handoff_refuses_and_kills_a_still_running_root() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    HANDOFF_TEST.set(Some(HandoffTest::RefuseLive));
    let result = spawn_with_memory(
        &registry,
        dir.path(),
        "while [ ! -f release ]; do sleep 0.1; done",
        false,
        Some(256),
        HashMap::new(),
    );
    HANDOFF_TEST.set(None);
    let root = HANDOFF_ROOT.with_borrow_mut(Option::take).unwrap();
    assert_eq!(result.unwrap_err(), "spawn aborted");
    assert_eq!(root.wait(PROCESS_EXIT_WAIT_MS), WAIT_OBJECT_0);
}

#[test]
fn windows_job_interrupted_piped_launch_is_cleaned_up() {
    use super::super::memory_limit::windows::Job;

    let test = format!(
        "{}::windows_job_interrupted_piped_launch_is_cleaned_up",
        module_path!().split_once("::").unwrap().1
    );
    if std::env::var_os(STOP_PHASE).is_some() {
        spawn(
            &BgTaskRegistry::default(),
            &std::env::current_dir().unwrap(),
            "printf ran > ran",
            false,
        );
        panic!("the launcher did not stop at the requested phase");
    }

    for (phase, retain_job) in [
        ("before-persist", false),
        ("after-persist", false),
        ("after-persist", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("tasks");
        let session = session_tasks_dir(&storage, SESSION);
        let mut launcher = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(STOP_PHASE, phase)
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let _launcher_cleanup = Process::open(launcher.id());
        let deadline = Instant::now() + Duration::from_secs(15);
        let (paths, pid) = loop {
            let paused = std::fs::read_dir(&session)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .find_map(|entry| {
                    let id = entry.file_name();
                    let layout = resolve_task_layout(&session, id.to_str()?).ok()?;
                    let pid = std::fs::read_to_string(layout.paths.dir.join("paused"))
                        .ok()?
                        .parse()
                        .ok()?;
                    Some((layout.paths, pid))
                });
            if let Some(paused) = paused {
                break paused;
            }
            assert!(
                launcher.try_wait().unwrap().is_none(),
                "launcher exited before {phase}"
            );
            assert!(
                Instant::now() < deadline,
                "launcher did not pause at {phase}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        let root = Process::open(pid);
        let checkpoint = read_task(&paths.json).unwrap();
        assert_eq!(checkpoint.status, BgTaskStatus::Starting);
        assert_eq!(
            checkpoint.child_pid,
            (phase == "after-persist").then_some(pid)
        );
        assert_eq!(root.wait(0), WAIT_TIMEOUT);
        let held = retain_job.then(|| Job::open(&paths.task_id, None).unwrap());
        launcher.kill().unwrap();
        launcher.wait().unwrap();

        if held.is_some() {
            // The test runner holds the job open across the launcher crash.
            // Replay must kill it rather than adopt the live, suspended root.
            assert_eq!(root.wait(0), WAIT_TIMEOUT);
        } else {
            assert_eq!(root.wait(PROCESS_EXIT_WAIT_MS), WAIT_OBJECT_0, "{phase}");
        }
        let restarted = BgTaskRegistry::default();
        restarted.replay_session(&storage, SESSION).unwrap();
        assert!(
            restarted.task(&paths.task_id).unwrap().is_terminal(),
            "{phase}"
        );
        assert_eq!(root.wait(PROCESS_EXIT_WAIT_MS), WAIT_OBJECT_0, "{phase}");
        assert!(!dir.path().join("ran").exists(), "{phase}");
    }
}

#[test]
fn windows_job_git_bash_exit_status_survives_registry_restart() {
    let dir = tempfile::tempdir().unwrap();
    let original = BgTaskRegistry::default();
    let task_id = spawn(
        &original,
        dir.path(),
        "while [ ! -f release ]; do sleep 0.1; done; exit 42",
        false,
    );
    let paths = original.task(&task_id).unwrap().paths.clone();
    let pid = read_task(&paths.json).unwrap().child_pid.unwrap();
    let root = Process::open(pid);
    original.detach();
    drop(original);
    let restarted = BgTaskRegistry::default();
    restarted
        .replay_session(&dir.path().join("tasks"), SESSION)
        .unwrap();
    assert!(!restarted.task(&task_id).unwrap().is_terminal());
    assert_eq!(root.wait(0), WAIT_TIMEOUT);
    std::fs::write(dir.path().join("release"), b"").unwrap();
    assert_eq!(root.wait(PROCESS_EXIT_WAIT_MS), WAIT_OBJECT_0);
    let done = restarted
        .status(&task_id, SESSION, None, None, 8192)
        .unwrap();
    assert_eq!(done.exit_code, Some(42), "{done:?}");
}

enum RecoveryJob {
    Legacy { keep_handle: bool },
    MissingNew,
}

fn replay_capped_windows_task(
    dir: &Path,
    job: RecoveryJob,
) -> (BgTaskRegistry, Arc<BgTask>, Process) {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY,
    };

    let task_id = random_slug();
    let storage = dir.join("tasks");
    let layout = create_task_layout(&storage, SESSION, &task_id).unwrap();
    let mut child = std::process::Command::new("ping.exe")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let root = Process::open(child.id());
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        SESSION.into(),
        "ping.exe -n 60 127.0.0.1".into(),
        dir.into(),
        None,
        None,
        false,
        false,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.child_pid = Some(child.id());
    metadata.record_child_identity(child.id());
    metadata.memory_policy = Some(super::super::memory_limit::MemoryPolicy {
        mib: 128,
        kind: "Windows job-object memory limit".into(),
        cgroup: None,
    });
    metadata.windows_job = matches!(job, RecoveryJob::MissingNew);
    let _legacy_handle = if let RecoveryJob::Legacy { keep_handle } = job {
        // The previous launcher named the capped job AFT-memory and did not
        // duplicate a handle into the child.
        let name: Vec<u16> = format!("Local\\AFT-memory-{task_id}")
            .encode_utf16()
            .chain([0])
            .collect();
        let job = unsafe { CreateJobObjectW(std::ptr::null(), name.as_ptr()) };
        assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY;
        limits.JobMemoryLimit = 128 * 1024 * 1024;
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of_val(&limits) as u32,
                )
            },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        assert_ne!(
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        keep_handle.then_some(job)
    } else {
        None
    };
    assert!(child.try_wait().unwrap().is_none());
    write_task_at(&layout, &metadata).unwrap();
    if !metadata.windows_job {
        let json = std::fs::read_to_string(&layout.paths.json).unwrap();
        assert!(!json.contains("\"windows_job\""));
    }
    let registry = BgTaskRegistry::default();
    // The test drives the memory check directly; the scheduler must not race
    // it by acting on the broken-job result first.
    registry
        .inner
        .watchdog_started
        .store(true, Ordering::SeqCst);
    registry.replay_session(&storage, SESSION).unwrap();
    let task = registry.task(&task_id).unwrap();
    assert!(!task.is_terminal());
    (registry, task, root)
}

#[test]
fn windows_memory_recovery_reopens_legacy_job_by_old_name() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, root) =
        replay_capped_windows_task(dir.path(), RecoveryJob::Legacy { keep_handle: true });
    assert_eq!(registry.memory_limit_exceeded(&task), None);
    assert_eq!(
        task.windows_job
            .as_ref()
            .unwrap()
            .active_processes()
            .unwrap(),
        1
    );
    assert!(registry
        .inner
        .memory_monitors
        .lock()
        .unwrap()
        .contains_key(&task.task_id));
    assert_eq!(root.wait(0), WAIT_TIMEOUT);
}

#[test]
fn windows_memory_recovery_keeps_capped_legacy_process_without_job_name() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, root) =
        replay_capped_windows_task(dir.path(), RecoveryJob::Legacy { keep_handle: false });
    assert_eq!(registry.memory_limit_exceeded(&task), None);
    assert!(task.windows_job.is_none());
    assert!(task
        .lock_state()
        .unwrap()
        .pending_terminal_override
        .is_none());
    assert_eq!(root.wait(0), WAIT_TIMEOUT);
}

#[test]
fn windows_memory_recovery_fails_closed_for_missing_new_job() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _root) = replay_capped_windows_task(dir.path(), RecoveryJob::MissingNew);
    assert_eq!(
        registry.memory_limit_exceeded(&task).as_deref(),
        Some("Command stopped: memory monitor recovery failed.")
    );
    assert_eq!(
        task.lock_state().unwrap().pending_terminal_override,
        Some(BgTaskStatus::Failed)
    );
}

#[test]
fn windows_job_piped_powershell_long_environment_refuses_only_capped_task() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let spawn = |cap, command| {
        registry.spawn_with_shell(
            SpawnPlan::Unsandboxed,
            command,
            super::super::BashShell::Powershell,
            PathBuf::from("pwsh.exe"),
            SESSION.into(),
            dir.path().into(),
            HashMap::from([("AFT_LONG_PIPE_ENV".into(), "x".repeat(8192))]),
            super::super::HardKill::After(Duration::from_secs(30)),
            cap,
            dir.path().join("tasks"),
            4,
            false,
            false,
            None,
        )
    };
    assert_eq!(
        spawn(Some(256), "New-Item capped-ran").unwrap_err(),
        super::super::windows_waiter::STARTER_PATH_REFUSAL,
    );
    let task_id = spawn(
        None,
        "while (!(Test-Path release)) { Start-Sleep -Milliseconds 20 }; Write-Output $env:AFT_LONG_PIPE_ENV.Length",
    )
    .unwrap();
    let paths = registry.task(&task_id).unwrap().paths.clone();
    let root = Process::open(read_task(&paths.json).unwrap().child_pid.unwrap());
    std::fs::write(dir.path().join("release"), b"").unwrap();
    assert_eq!(root.wait(PROCESS_EXIT_WAIT_MS), WAIT_OBJECT_0);
    assert_eq!(
        std::fs::read_to_string(&paths.stdout).unwrap().trim(),
        "8192"
    );
    assert!(!paths.dir.join("powershell-waiter.bat").exists());
    assert!(!dir.path().join("capped-ran").exists());
}

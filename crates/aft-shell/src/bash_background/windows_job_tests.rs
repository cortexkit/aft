use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const SESSION: &str = "windows-job";
const SYNCHRONIZE: u32 = 0x0010_0000;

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
            HashMap::new(),
            timeout,
            None,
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
            HashMap::new(),
            timeout,
            None,
            dir.join("tasks"),
            4,
            false,
            false,
            None,
        )
    }
    .unwrap()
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

    // Red control: the previous implementation's taskkill cannot see a
    // descendant once the wrapper and intermediate Bash processes have gone.
    let _ = terminate_pid(root_pid);
    assert_eq!(sleep.wait(0), WAIT_TIMEOUT, "taskkill reached the orphan");
    registry.kill_scope(&scope);
    assert_eq!(
        sleep.wait(0),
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
    assert_eq!(sleep.wait(0), WAIT_OBJECT_0);
}

#[test]
fn windows_job_assignment_refusal_releases_command_for_taskkill_fallback() {
    use super::super::memory_limit::windows::REFUSE_ASSIGNMENT;
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    REFUSE_ASSIGNMENT.with(|refuse| refuse.set(true));
    let id = spawn(
        &registry,
        dir.path(),
        "printf ready > ready; while [ ! -f release ]; do sleep 0.1; done",
        false,
    );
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
    let killed = registry.kill(&id, SESSION).unwrap();
    assert_eq!(killed.info.status, BgTaskStatus::Killed);
    assert_eq!(root.wait(2_000), WAIT_OBJECT_0);
    // Also let any child missed by taskkill stop without waiting for the watchdog.
    std::fs::write(dir.path().join("release"), b"").unwrap();
}

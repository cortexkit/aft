use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, WaitForSingleObject, PROCESS_DUP_HANDLE, PROCESS_SET_QUOTA,
    PROCESS_TERMINATE,
};

// WinNT.h message code; windows-sys exposes the job APIs but not this macro.
const JOB_OBJECT_MSG_JOB_MEMORY_LIMIT: u32 = 10;
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};

#[cfg(test)]
#[path = "memory_limit_windows_test_trace.rs"]
pub(crate) mod test_trace;

const JOB_QUERY: u32 = 0x0004;
const JOB_TERMINATE: u32 = 0x0008;
const SETTLE_WAIT: Duration = Duration::from_secs(2);
// DuplicateHandle can lose access to the exiting root before its process handle signals.
const HANDOFF_EXIT_WAIT_MS: u32 = 500;
const JOB_REFUSAL: &str = "The command did not run: AFT can't apply the memory limit here, because Windows refused to set up the process group that enforces it.";

#[derive(Debug)]
pub(in crate::bash_background) struct Job {
    handle: OwnedHandle,
    port: Option<OwnedHandle>,
    limit: Option<usize>,
    kill_during_setup: bool,
    #[cfg(test)]
    trace: Option<test_trace::Writer>,
}

impl Job {
    pub fn prepare(mib: Option<u64>, task_id: &str) -> Result<Option<Arc<Self>>, String> {
        Self::prepare_with(mib, task_id, false)
    }

    pub fn prepare_suspended(mib: Option<u64>, task_id: &str) -> Result<Option<Arc<Self>>, String> {
        Self::prepare_with(mib, task_id, true)
    }

    fn prepare_with(
        mib: Option<u64>,
        task_id: &str,
        kill_during_setup: bool,
    ) -> Result<Option<Arc<Self>>, String> {
        let mib = mib.filter(|&mib| mib != 0);
        match Self::new(mib, task_id, kill_during_setup) {
            Ok(job) => Ok(Some(Arc::new(job))),
            Err(error) if mib.is_some() => Err(refuse_job(task_id, &error)),
            Err(error) => {
                warn_fallback(task_id, &error);
                Ok(None)
            }
        }
    }

    pub fn name(task_id: &str) -> String {
        format!("Local\\AFT-shell-{task_id}")
    }

    fn new(mib: Option<u64>, task_id: &str, kill_during_setup: bool) -> Result<Self, String> {
        let name = Self::name(task_id);
        #[cfg(test)]
        let trace = test_trace::Writer::current(&name);
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let limit = mib.map(memory_bytes).transpose()?;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), name.as_ptr());
            let existed = GetLastError() == ERROR_ALREADY_EXISTS;
            let handle = owned(handle).map_err(|error| format!("CreateJobObjectW: {error}"))?;
            if existed {
                return Err("a job with this task ID already exists".into());
            }
            let mut job = Self {
                handle,
                port: None,
                limit,
                kill_during_setup,
                #[cfg(test)]
                trace,
            };
            if kill_during_setup || limit.is_some() {
                job.set_limits(kill_during_setup)?;
            }
            if limit.is_none() {
                return Ok(job);
            }
            let port = owned(CreateIoCompletionPort(
                INVALID_HANDLE_VALUE,
                std::ptr::null_mut(),
                0,
                1,
            ))
            .map_err(|error| format!("CreateIoCompletionPort: {error}"))?;
            let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: 1_usize as *mut _,
                CompletionPort: port.as_raw_handle(),
            };
            if SetInformationJobObject(
                job.raw(),
                JobObjectAssociateCompletionPortInformation,
                (&association as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                std::mem::size_of_val(&association) as u32,
            ) == 0
            {
                return Err(format!(
                    "associate job completion port: {}",
                    io::Error::last_os_error()
                ));
            }
            job.port = Some(port);
            Ok(job)
        }
    }

    pub fn open(task_id: &str, mib: Option<u64>) -> Result<Self, String> {
        Self::open_named(Self::name(task_id), mib)
    }

    pub fn open_legacy_memory_job(task_id: &str, mib: u64) -> Result<Self, String> {
        Self::open_named(format!("Local\\AFT-memory-{task_id}"), Some(mib))
    }

    fn open_named(name: String, mib: Option<u64>) -> Result<Self, String> {
        let limit = mib.map(memory_bytes).transpose()?;
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let handle = unsafe { owned(OpenJobObjectW(JOB_QUERY | JOB_TERMINATE, 0, name.as_ptr())) }
            .map_err(|error| format!("OpenJobObjectW: {error}"))?;
        Ok(Self {
            handle,
            port: None,
            limit,
            kill_during_setup: false,
            #[cfg(test)]
            trace: None,
        })
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    fn set_limits(&self, kill_on_close: bool) -> Result<(), String> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if let Some(limit) = self.limit {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.JobMemoryLimit = limit;
        }
        if kill_on_close {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        let ok = unsafe {
            SetInformationJobObject(
                self.raw(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(format!(
                "set Windows job limits: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub fn finish_suspended_setup(&self, root: &std::process::Child) -> Result<(), String> {
        // After the root resumes and its identity is durable, the job must
        // outlive AFT. Until then, only AFT can hold a job handle so its death
        // closes the last handle and removes an interrupted launch.
        self.set_limits(false)?;
        let root = root.as_raw_handle();
        if let Err(error) = self.retain_in_root(root) {
            let timeout_ms = if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                HANDOFF_EXIT_WAIT_MS
            } else {
                0
            };
            if !handoff_root_exited(root, timeout_ms) {
                return Err(retain_job_error(error));
            }
        }
        Ok(())
    }

    pub fn attach_pending(
        job: &mut Option<Arc<Self>>,
        task_id: &str,
        pid: u32,
    ) -> Result<(), String> {
        if let Some(pending) = job.as_ref() {
            if let Err(error) = pending.attach(pid) {
                if pending.limit.is_some() {
                    return Err(refuse_job(task_id, &error));
                }
                *job = None;
                warn_fallback(task_id, &error);
            }
        }
        Ok(())
    }

    fn attach(&self, pid: u32) -> Result<(), String> {
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            trace.attach_begin(pid);
        }
        let result = self.attach_root(pid);
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            trace.event(&format!("attach_result {result:?}"));
            trace.event(&test_trace::process("waiter", pid, self.raw()));
        }
        result
    }

    fn attach_root(&self, pid: u32) -> Result<(), String> {
        #[cfg(test)]
        if REFUSE_ASSIGNMENT.with(std::cell::Cell::get) {
            return Err("injected AssignProcessToJobObject refusal".into());
        }
        unsafe {
            let root = owned(OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_DUP_HANDLE,
                0,
                pid,
            ))
            .map_err(|error| format!("open gated root: {error}"))?;
            if !self.kill_during_setup {
                self.retain_in_root(root.as_raw_handle())
                    .map_err(retain_job_error)?;
            }
            if AssignProcessToJobObject(self.raw(), root.as_raw_handle()) == 0 {
                return Err(format!(
                    "AssignProcessToJobObject: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    fn retain_in_root(&self, root: HANDLE) -> io::Result<()> {
        #[cfg(test)]
        if HANDOFF_TEST.get() == Some(HandoffTest::RefuseLive) {
            return Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
        }
        // A job's name disappears when the last handle closes, even if it has
        // members. The root keeps a query-only handle so replay can reopen it.
        let mut retained = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.raw(),
                root,
                &mut retained,
                JOB_QUERY,
                0,
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn exceeded(&self) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            trace.sample(self.peak(), limit);
        }
        // Limit the notification drain so a fork-heavy command cannot monopolize a tick.
        for _ in 0..64 {
            let mut message = 0;
            let mut key = 0;
            let mut overlapped = std::ptr::null_mut();
            if !self.port.as_ref().is_some_and(|port| unsafe {
                GetQueuedCompletionStatus(
                    port.as_raw_handle(),
                    &mut message,
                    &mut key,
                    &mut overlapped,
                    0,
                ) != 0
            }) {
                break;
            }
            if message == JOB_OBJECT_MSG_JOB_MEMORY_LIMIT {
                #[cfg(test)]
                if let Some(trace) = &self.trace {
                    trace.event("job_memory_limit_notification");
                }
                return true;
            }
        }
        // Job-memory notifications are best effort. Peak accounting remains queryable
        // while this handle is held, even after the last process in the job exits.
        self.peak().is_some_and(|peak| peak >= limit)
    }

    fn peak(&self) -> Option<usize> {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw(),
                JobObjectExtendedLimitInformation,
                (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(limits.PeakJobMemoryUsed)
    }

    pub fn outcome_note(&self) -> Option<&'static str> {
        self.peak()
            .is_none_or(|peak| self.limit.is_some_and(|limit| peak < limit))
            .then_some(
                "Windows job memory accounting did not confirm whether the memory cap was hit.",
            )
    }

    pub fn terminate(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            trace.event("job_kill_begin");
        }
        let terminated = unsafe { TerminateJobObject(self.raw(), 137) };
        let result = if terminated != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            trace.event(&format!("job_kill_result {result:?}"));
        }
        result
    }

    pub fn active_processes(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Ok(info.ActiveProcesses)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn wait_empty(&self) -> Result<(), String> {
        let deadline = Instant::now() + SETTLE_WAIT;
        loop {
            let active = self
                .active_processes()
                .map_err(|error| format!("query job accounting: {error}"))?;
            if active == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "Windows Job Object still has {active} active processes"
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn handoff_root_exited(root: HANDLE, timeout_ms: u32) -> bool {
    #[cfg(test)]
    if timeout_ms == 0 && HANDOFF_TEST.get() == Some(HandoffTest::ExitFirst) {
        // Model the instant when DuplicateHandle already fails but the process
        // handle has not signaled. A subsequent bounded wait sees the real exit.
        return false;
    }
    (unsafe { WaitForSingleObject(root, timeout_ms) }) == WAIT_OBJECT_0
}

fn retain_job_error(error: io::Error) -> String {
    format!("retain job in root: {error}")
}

fn memory_bytes(mib: u64) -> Result<usize, String> {
    mib.checked_mul(1024 * 1024)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| "memory cap exceeds platform address space".into())
}

unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

pub(in crate::bash_background) fn warn_fallback(task_id: &str, error: &str) {
    tracing::warn!(task_id = %task_id, error = %error, "Windows bash task will use taskkill without a Job Object or memory cap");
}

fn refuse_job(task_id: &str, error: &str) -> String {
    tracing::warn!(task_id = %task_id, error = %error, "Windows bash task cannot enforce its memory limit");
    JOB_REFUSAL.into()
}

pub(in crate::bash_background) fn without_job(
    job: &mut Option<Arc<Job>>,
    task_id: &str,
    error: &str,
    refusal: &str,
) -> Result<(), String> {
    if job.as_ref().is_some_and(|job| job.limit.is_some()) {
        return Err(refusal.into());
    }
    if job.take().is_some() {
        warn_fallback(task_id, error);
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::bash_background) enum HandoffTest {
    ExitFirst,
    RefuseLive,
}

#[cfg(test)]
thread_local! {
    pub(in crate::bash_background) static REFUSE_ASSIGNMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(in crate::bash_background) static HANDOFF_TEST: std::cell::Cell<Option<HandoffTest>> = const { std::cell::Cell::new(None) };
}

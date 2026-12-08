use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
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
const JOB_REFUSAL: &str = "The command did not run: AFT can't apply the memory limit here, because Windows refused to set up the process group that enforces it.";

#[derive(Debug)]
pub(in crate::bash_background) struct Job {
    handle: OwnedHandle,
    port: Option<OwnedHandle>,
    limit: Option<usize>,
    #[cfg(test)]
    trace: Option<test_trace::Writer>,
}

impl Job {
    pub fn prepare(mib: Option<u64>, task_id: &str) -> Result<Option<Arc<Self>>, String> {
        let mib = mib.filter(|&mib| mib != 0);
        match Self::new(mib, task_id) {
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

    pub fn new(mib: Option<u64>, task_id: &str) -> Result<Self, String> {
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
                #[cfg(test)]
                trace,
            };
            let Some(limit) = limit else { return Ok(job) };
            let port = owned(CreateIoCompletionPort(
                INVALID_HANDLE_VALUE,
                std::ptr::null_mut(),
                0,
                1,
            ))
            .map_err(|error| format!("CreateIoCompletionPort: {error}"))?;
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            // Closing AFT's handle must not terminate detached tasks.
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.JobMemoryLimit = limit;
            if SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(format!(
                    "set job memory limit: {}",
                    io::Error::last_os_error()
                ));
            }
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
        let limit = mib.map(memory_bytes).transpose()?;
        let name: Vec<u16> = Self::name(task_id).encode_utf16().chain([0]).collect();
        let handle = unsafe { owned(OpenJobObjectW(JOB_QUERY | JOB_TERMINATE, 0, name.as_ptr())) }
            .map_err(|error| format!("OpenJobObjectW: {error}"))?;
        Ok(Self {
            handle,
            port: None,
            limit,
            #[cfg(test)]
            trace: None,
        })
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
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
            // A job's name disappears when the last handle closes, even if it
            // still has members. Let the gated root keep a non-inheritable,
            // query-only handle so another AFT can open the job after restart.
            let mut retained = std::ptr::null_mut();
            if DuplicateHandle(
                GetCurrentProcess(),
                self.raw(),
                root.as_raw_handle(),
                &mut retained,
                JOB_QUERY,
                0,
                0,
            ) == 0
            {
                return Err(format!(
                    "retain job in gated root: {}",
                    io::Error::last_os_error()
                ));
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
    crate::slog_warn!("Windows bash task {task_id} will use taskkill without a Job Object or job memory cap: {error}");
}

fn refuse_job(task_id: &str, error: &str) -> String {
    crate::slog_warn!("Windows bash task {task_id} cannot enforce its memory limit: {error}");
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
thread_local! {
    pub(in crate::bash_background) static REFUSE_ASSIGNMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

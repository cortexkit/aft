//! Per-call Windows containment and kernel-backed helper identities.

#[cfg(windows)]
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    process::Child,
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    Security::*,
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
};

#[cfg(windows)]
#[derive(Debug)]
pub struct WindowsJob {
    handle: OwnedHandle,
    // Task completion invalidates pipe/TCP secret-caller membership immediately.
    // Handle cleanup can lag while I/O and completion work drain, so existing
    // CallSessions must refuse even when they still hold this Job's handle.
    active: std::sync::atomic::AtomicBool,
}

#[cfg(windows)]
impl WindowsJob {
    /// A separate, unnamed Job exists even when the call has no memory limit.
    /// Neither breakaway flag is enabled, so descendants inherit containment.
    pub fn new() -> io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            active: std::sync::atomic::AtomicBool::new(true),
        })
    }

    pub fn revoke(&self) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn contains(&self, process: &impl AsRawHandle) -> io::Result<bool> {
        if !self.is_active() {
            return Ok(false);
        }
        let mut member = 0;
        if unsafe {
            IsProcessInJob(
                process.as_raw_handle(),
                self.handle.as_raw_handle(),
                &mut member,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(member != 0 && self.is_active())
    }

    /// Every process currently in the Job, for tests that check containment.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn process_ids_for_test(&self) -> io::Result<Vec<u32>> {
        const CAPACITY: usize = 256;
        // JOBOBJECT_BASIC_PROCESS_ID_LIST ends in a one-element array that
        // Windows fills past its declared length.
        let header = std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        let bytes = header + CAPACITY * std::mem::size_of::<usize>();
        let mut buffer = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
        if unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                bytes as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let list = buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        Ok(unsafe {
            let count = (*list).NumberOfProcessIdsInList as usize;
            let first = std::ptr::addr_of!((*list).ProcessIdList).cast::<usize>();
            std::slice::from_raw_parts(first, count)
                .iter()
                .map(|&pid| pid as u32)
                .collect()
        })
    }

    /// The caller must set CREATE_SUSPENDED before spawning. A failed assignment
    /// or resume kills the child; it must never run outside the call's Job.
    pub fn assign_and_resume(&self, child: &mut Child) -> io::Result<()> {
        let result = self
            .assign_suspended(child)
            .and_then(|()| resume_primary_thread(child.id()));
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    /// Assign a child that stays suspended for a caller that resumes it after
    /// its own setup. A failed assignment kills the child.
    pub fn assign_keeping_suspended(&self, child: &mut Child) -> io::Result<()> {
        let result = self.assign_suspended(child);
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn assign_suspended(&self, child: &Child) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(self.handle.as_raw_handle(), child.as_raw_handle()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> io::Result<()> {
    // std::process::Child retains the process handle, not the initial thread
    // handle. Before its first resume the child has only its initial thread.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of_val(&entry) as u32;
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            let raw = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "suspended child has no initial thread",
    ))
}

#[cfg(windows)]
#[derive(Debug)]
pub struct ProcessHandle(pub OwnedHandle);

#[cfg(windows)]
impl ProcessHandle {
    pub fn open(pid: u32) -> io::Result<Self> {
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    pub fn identity(&self) -> io::Result<super::caller::ProcessIdentity> {
        use windows_sys::Win32::Foundation::{FILETIME, WAIT_TIMEOUT};
        let mut creation: FILETIME = unsafe { std::mem::zeroed() };
        let mut exit = creation;
        let mut kernel = creation;
        let mut user = creation;
        let raw = self.0.as_raw_handle();
        if unsafe { WaitForSingleObject(raw, 0) } != WAIT_TIMEOUT
            || unsafe { GetProcessTimes(raw, &mut creation, &mut exit, &mut kernel, &mut user) }
                == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(super::caller::ProcessIdentity {
            pid: unsafe { GetProcessId(raw) },
            start_time: (u64::from(creation.dwHighDateTime) << 32)
                | u64::from(creation.dwLowDateTime),
        })
    }
}

#[cfg(windows)]
pub fn user_token() -> io::Result<OwnedHandle> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// A random AppContainer capability that belongs to one sandboxed call.
///
/// The Windows sandbox runs a command with an AppContainer token. Such a token
/// can't open an object whose access list names only the user: Windows also
/// requires an entry for the container or for one of its capabilities. The call's
/// sandbox request names this capability and the call's pipe grants it access, so
/// its container can open its own pipe and no other container can. The capability
/// gives the container nothing else. The listener still checks Job membership,
/// process identity and program image for every caller.
///
/// This type has no `Debug`, so the name can't reach a log through formatting.
#[cfg(windows)]
pub struct CallCapability {
    name: String,
    sid: String,
}

#[cfg(windows)]
impl CallCapability {
    pub fn generate() -> io::Result<Self> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let name = format!("aftSecret{:032x}", u128::from_le_bytes(random));
        let sid = capability_sid(&name)?;
        Ok(Self { name, sid })
    }

    /// For the call's own sandbox request only.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// The SID Windows gives a container that was started with capability `name`.
#[cfg(windows)]
fn capability_sid(name: &str) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    let name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let mut groups = std::ptr::null_mut();
    let mut group_count = 0;
    let mut sids = std::ptr::null_mut();
    let mut sid_count = 0;
    if unsafe {
        DeriveCapabilitySidsFromName(
            name.as_ptr(),
            &mut groups,
            &mut group_count,
            &mut sids,
            &mut sid_count,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let result = if sid_count == 1 {
        sid_text(unsafe { *sids })
    } else {
        Err(io::Error::other("Windows derived no single capability SID"))
    };
    for (list, count) in [(groups, group_count), (sids, sid_count)] {
        for index in 0..count as usize {
            unsafe { LocalFree((*list.add(index)).cast()) };
        }
        unsafe { LocalFree(list.cast()) };
    }
    result
}

#[cfg(windows)]
fn sid_text(sid: PSID) -> io::Result<String> {
    use windows_sys::Win32::{
        Foundation::LocalFree, Security::Authorization::ConvertSidToStringSidW,
    };
    let mut text = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut count = 0;
    while unsafe { *text.add(count) } != 0 {
        count += 1;
    }
    let result = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, count) });
    unsafe { LocalFree(text.cast()) };
    Ok(result)
}

/// The user gets full access. A sandboxed call's capability gets read and write,
/// which is what ssh asks for when it opens an agent pipe. On pipes, write also
/// includes the right to create another server instance. The sandbox test
/// `windows_mxc_secrets_guest_cannot_join_an_agent_pipe_as_a_server` checks that
/// a container still can't add one to AFT's pipe.
#[cfg(windows)]
fn helper_pipe_access(user: &str, capability: Option<&CallCapability>) -> String {
    let mut access = format!("D:P(A;;GA;;;{user})");
    if let Some(capability) = capability {
        access.push_str(&format!("(A;;GRGW;;;{})", capability.sid));
    }
    access
}

/// Construct a pipe with a protected access-control list. It allows the invoking
/// user's security identifier (SID) and, for a sandboxed call, that call's
/// capability. The handle is overlapped so a listener can adopt it into its async
/// runtime.
#[cfg(windows)]
pub fn create_helper_pipe(
    name: &OsStr,
    capability: Option<&CallCapability>,
) -> io::Result<OwnedHandle> {
    create_helper_pipe_instance(name, capability, true)
}

/// Open the next instance while the listener still owns a connected instance
/// of the same pipe. It has the same access-control list as the first.
#[cfg(windows)]
pub fn create_next_helper_pipe(
    name: &OsStr,
    capability: Option<&CallCapability>,
) -> io::Result<OwnedHandle> {
    create_helper_pipe_instance(name, capability, false)
}

#[cfg(windows)]
fn create_helper_pipe_instance(
    name: &OsStr,
    capability: Option<&CallCapability>,
    first: bool,
) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        },
        System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            PIPE_WAIT,
        },
    };
    let token = user_token()?;
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut len,
        )
    };
    let mut buffer = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let sddl = helper_pipe_access(&sid_text(user.User.Sid)?, capability)
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut descriptor = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let name = name.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let open_mode = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            2,
            4096,
            4096,
            0,
            &attributes,
        )
    };
    let error = io::Error::last_os_error();
    unsafe { LocalFree(descriptor) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(error);
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

#[cfg(all(test, windows))]
mod windows_confinement {
    use super::*;
    use crate::local_secret::{
        caller::{CallSession, ProcessIdentity},
        refusal::Program,
    };
    use std::{
        os::windows::process::CommandExt,
        process::Command,
        sync::Arc,
        time::{Duration, Instant},
    };

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn client(script: &str, job: Option<&WindowsJob>) -> Running {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        command.creation_flags(CREATE_NO_WINDOW | if job.is_some() { CREATE_SUSPENDED } else { 0 });
        let mut child = Running(command.spawn().unwrap());
        if let Some(job) = job {
            job.assign_and_resume(&mut child.0).unwrap();
        }
        child
    }

    #[test]
    fn windows_confinement_tcp_rejects_same_user_outside_call_job() {
        use std::net::TcpListener;
        let job = Arc::new(WindowsJob::new().unwrap());
        let leader = client("Start-Sleep -Seconds 60", Some(&job));
        let identity = ProcessIdentity::of_pid(leader.0.id(), Program::Git).unwrap();
        let session = CallSession::with_job(identity, job.clone(), Program::Git).unwrap();
        for inside in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let script = format!("$c=[System.Net.Sockets.TcpClient]::new('127.0.0.1',{port}); Start-Sleep -Seconds 60");
            let _child = client(&script, inside.then_some(job.as_ref()));
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(error) => panic!("TCP client did not connect: {error}"),
                }
            };
            let caller = session.verify_tcp(
                stream.peer_addr().ok(),
                stream.local_addr().ok(),
                Program::Git,
            );
            assert_eq!(caller.is_ok(), inside);
            if let Ok(caller) = caller {
                caller.recheck(&session, Program::Git).unwrap();
            }
        }
    }

    #[test]
    fn windows_confinement_pipe_uses_kernel_pid_and_holds_process_handle() {
        let job = Arc::new(WindowsJob::new().unwrap());
        let leader = client("Start-Sleep -Seconds 60", Some(&job));
        let identity = ProcessIdentity::of_pid(leader.0.id(), Program::Ssh).unwrap();
        let session = CallSession::with_job(identity, job.clone(), Program::Ssh).unwrap();
        for inside in [true, false] {
            let short_name = format!("aft-confinement-{}-{inside}", std::process::id());
            let pipe =
                create_helper_pipe(OsStr::new(&format!(r"\\.\pipe\{short_name}")), None).unwrap();
            let script = format!("$p=[System.IO.Pipes.NamedPipeClientStream]::new('.', '{short_name}', [System.IO.Pipes.PipeDirection]::InOut); $p.Connect(10000); Start-Sleep -Seconds 60");
            let mut child = client(&script, inside.then_some(job.as_ref()));
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let mut pid = 0;
                if unsafe {
                    windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
                        pipe.as_raw_handle(),
                        &mut pid,
                    )
                } != 0
                {
                    break;
                }
                assert!(Instant::now() < deadline, "pipe client did not connect");
                std::thread::sleep(Duration::from_millis(20));
            }
            let caller = session.verify_pipe(&pipe, Program::Ssh);
            assert_eq!(caller.is_ok(), inside);
            if let Ok(caller) = caller {
                assert_eq!(caller.identity().pid, child.0.id());
                caller.recheck(&session, Program::Ssh).unwrap();
                child.0.kill().unwrap();
                child.0.wait().unwrap();
                assert!(caller.recheck(&session, Program::Ssh).is_err());
            }
        }
    }

    #[test]
    fn windows_confinement_pipe_dacl_has_only_invoking_sid() {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        };
        let name = format!(r"\\.\pipe\aft-confinement-acl-{}", std::process::id());
        let pipe = create_helper_pipe(OsStr::new(&name), None).unwrap();
        assert_eq!(
            create_helper_pipe(OsStr::new(&name), None)
                .unwrap_err()
                .raw_os_error(),
            Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32),
            "the first-instance check must reject a name already in use"
        );
        let mut descriptor = std::ptr::null_mut();
        let mut acl = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                GetSecurityInfo(
                    pipe.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut acl,
                    std::ptr::null_mut(),
                    &mut descriptor,
                )
            },
            0
        );
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe {
                GetAclInformation(
                    acl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of_val(&info) as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        assert_eq!(info.AceCount, 1);
        let mut ace = std::ptr::null_mut();
        assert_ne!(unsafe { GetAce(acl, 0, &mut ace) }, 0);
        let ace = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        assert_eq!(ace.Header.AceType, 0); // ACCESS_ALLOWED_ACE_TYPE
        let token = user_token().unwrap();
        let mut len = 0;
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                std::ptr::null_mut(),
                0,
                &mut len,
            )
        };
        let mut buffer = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        assert_ne!(
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    len,
                    &mut len,
                )
            },
            0
        );
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        assert_ne!(
            unsafe {
                EqualSid(
                    (&ace.SidStart as *const u32).cast_mut().cast(),
                    user.User.Sid,
                )
            },
            0
        );
        unsafe { LocalFree(descriptor) };
    }

    #[test]
    fn mxc_pipe_access_adds_only_the_calls_own_capability() {
        assert_eq!(
            helper_pipe_access("S-1-5-21-1", None),
            "D:P(A;;GA;;;S-1-5-21-1)"
        );
        let first = CallCapability::generate().unwrap();
        let second = CallCapability::generate().unwrap();
        assert_ne!(first.name(), second.name());
        assert_ne!(first.sid, second.sid);
        // A named capability's SID starts with S-1-15-3-1024; well-known
        // capabilities, such as internet access, have short ones.
        assert!(first.sid.starts_with("S-1-15-3-1024-"), "{}", first.sid);
        assert_eq!(
            helper_pipe_access("S-1-5-21-1", Some(&first)),
            format!("D:P(A;;GA;;;S-1-5-21-1)(A;;GRGW;;;{})", first.sid)
        );
        // Windows must accept the access list, not only format it.
        let name = format!(r"\\.\pipe\aft-capability-{}", std::process::id());
        create_helper_pipe(OsStr::new(&name), Some(&first)).unwrap();
    }

    #[test]
    fn windows_confinement_call_job_has_no_breakaway_limits() {
        let job = WindowsJob::new().unwrap();
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe {
                QueryInformationJobObject(
                    job.handle.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                )
            },
            0
        );
        assert_eq!(
            info.BasicLimitInformation.LimitFlags
                & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK),
            0
        );
    }
}

//! Kernel-backed process checks for a call's local-secret listeners.

use super::refusal::{Program, Refusal};
use super::trusted_binary::{unverified, TrustedBinary};
use std::process::Child;

/// Start time is an opaque OS value, never a wall-clock timestamp supplied by a
/// helper. Linux uses clock ticks since boot; macOS uses microseconds since epoch;
/// Windows uses the process creation FILETIME.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
}

impl ProcessIdentity {
    /// Peer credentials already prove the UID. Read only the kernel start time
    /// here, not the process directory or its executable: a hardened reader is
    /// non-dumpable and need not expose those to same-UID peers.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn from_peer_pid(pid: u32) -> Option<Self> {
        #[cfg(target_os = "linux")]
        let start_time = linux_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?.0;
        #[cfg(target_os = "macos")]
        let start_time = {
            let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
            let info = libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid, 0).ok()?;
            if info.pbi_status == 5 {
                return None;
            }
            info.pbi_start_tvsec
                .checked_mul(1_000_000)?
                .checked_add(info.pbi_start_tvusec)?
        };
        (start_time > 0).then_some(Self { pid, start_time })
    }

    pub fn of_pid(pid: u32, program: Program) -> Result<Self, Refusal<'static>> {
        #[cfg(not(windows))]
        {
            snapshot(pid)
                .map(|snapshot| snapshot.identity)
                .ok_or_else(|| unverified(program))
        }
        #[cfg(windows)]
        {
            super::windows_job::ProcessHandle::open(pid)
                .and_then(|process| process.identity())
                .map_err(|_| unverified(program))
        }
    }

    /// Capture immediately after spawn, before allowing the child to run the
    /// command. This does not read its image, so it also works for setuid sudo.
    pub fn of_spawned(child: &Child, program: Program) -> Result<Self, Refusal<'static>> {
        Self::of_pid(child.id(), program)
    }
}

#[derive(Clone, Debug)]
pub struct CallSession {
    leader: ProcessIdentity,
    #[cfg(not(windows))]
    invoking_uid: u32,
    #[cfg(windows)]
    job: std::sync::Arc<super::windows_job::WindowsJob>,
}

impl CallSession {
    /// Use the leader identity recorded at spawn, not a fresh identity inferred
    /// from a later connection. A shell may change its image with exec.
    #[cfg(not(windows))]
    pub fn new(
        leader: ProcessIdentity,
        invoking_uid: u32,
        program: Program,
    ) -> Result<Self, Refusal<'static>> {
        let session = Self {
            leader,
            invoking_uid,
        };
        session.check_leader(program)?;
        Ok(session)
    }

    /// Use the exact Job retained by the registry for this task, not any Job
    /// containing the daemon or another call by the same user.
    #[cfg(windows)]
    pub fn with_job(
        leader: ProcessIdentity,
        job: std::sync::Arc<super::windows_job::WindowsJob>,
        program: Program,
    ) -> Result<Self, Refusal<'static>> {
        let process =
            super::windows_job::ProcessHandle::open(leader.pid).map_err(|_| unverified(program))?;
        if process.identity().ok() != Some(leader) || !job.contains(&process.0).unwrap_or(false) {
            return Err(unverified(program));
        }
        Ok(Self { leader, job })
    }

    pub fn leader(&self) -> ProcessIdentity {
        self.leader
    }

    #[cfg(not(windows))]
    fn check_leader(&self, program: Program) -> Result<(), Refusal<'static>> {
        self.check_leader_with(program, &snapshot)
    }

    #[cfg(not(windows))]
    fn check_leader_with(
        &self,
        program: Program,
        read: &impl Fn(u32) -> Option<Snapshot>,
    ) -> Result<(), Refusal<'static>> {
        let leader = read(self.leader.pid).ok_or_else(|| unverified(program))?;
        if leader.identity != self.leader || leader.session != self.leader.pid {
            return Err(unverified(program));
        }
        Ok(())
    }

    /// Checks session membership and user before any program-specific protocol
    /// check. For TCP connections, supply a pid attributed by the kernel, never
    /// one supplied in a protocol message.
    pub fn verify_session(
        &self,
        peer_pid: u32,
        program: Program,
    ) -> Result<VerifiedCaller, Refusal<'static>> {
        #[cfg(not(windows))]
        {
            self.verify_session_with(peer_pid, program, &snapshot)
        }
        #[cfg(windows)]
        {
            let process = std::sync::Arc::new(
                super::windows_job::ProcessHandle::open(peer_pid)
                    .map_err(|_| unverified(program))?,
            );
            let identity = process.identity().map_err(|_| unverified(program))?;
            if !self.job.contains(&process.0).unwrap_or(false) {
                return Err(unverified(program));
            }
            Ok(VerifiedCaller {
                identity,
                process,
                job: self.job.clone(),
            })
        }
    }

    #[cfg(not(windows))]
    fn verify_session_with(
        &self,
        peer_pid: u32,
        program: Program,
        read: &impl Fn(u32) -> Option<Snapshot>,
    ) -> Result<VerifiedCaller, Refusal<'static>> {
        self.check_leader_with(program, read)?;
        let peer = read(peer_pid).ok_or_else(|| unverified(program))?;
        if peer.session != self.leader.pid || peer.uid != self.invoking_uid {
            return Err(unverified(program));
        }
        self.check_leader_with(program, read)?;
        Ok(VerifiedCaller {
            identity: peer.identity,
        })
    }

    /// The pipe's kernel client id is authoritative; a protocol pid is never used.
    /// VerifiedCaller owns the opened process handle until delivery ends.
    #[cfg(windows)]
    pub fn verify_pipe(
        &self,
        pipe: &impl std::os::windows::io::AsRawHandle,
        program: Program,
    ) -> Result<VerifiedCaller, Refusal<'static>> {
        let mut pid = 0;
        if unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
                pipe.as_raw_handle(),
                &mut pid,
            )
        } == 0
        {
            return Err(unverified(program));
        }
        self.verify_session(pid, program)
    }

    /// Attribute a loopback IPv4 proxy connection using the kernel TCP table,
    /// by the addresses of its client and of the proxy's end.
    /// Unsupported address families fail closed, never falling back to the user.
    #[cfg(windows)]
    pub fn verify_tcp(
        &self,
        client: Option<std::net::SocketAddr>,
        server: Option<std::net::SocketAddr>,
        program: Program,
    ) -> Result<VerifiedCaller, Refusal<'static>> {
        self.verify_session(
            tcp_peer_pid(client, server).ok_or_else(|| unverified(program))?,
            program,
        )
    }

    /// For the log after [`Self::verify_tcp`] refused: the first step that fails
    /// now, with Windows' own error where there is one.
    #[cfg(windows)]
    pub fn refused_tcp_step(
        &self,
        client: Option<std::net::SocketAddr>,
        server: Option<std::net::SocketAddr>,
    ) -> String {
        let last_error = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let Some(pid) = tcp_peer_pid(client, server) else {
            return format!("connection_table:{}", last_error());
        };
        let process = match super::windows_job::ProcessHandle::open(pid) {
            Ok(process) => process,
            Err(error) => return format!("open:{}", error.raw_os_error().unwrap_or(0)),
        };
        if process.identity().is_err() {
            return format!("identity:{}", last_error());
        }
        if !self.job.is_active() {
            return "job_ended".to_owned();
        }
        match self.job.contains(&process.0) {
            Ok(true) => "none_on_second_look".to_owned(),
            Ok(false) => "outside_job".to_owned(),
            Err(error) => format!("job_query:{}", error.raw_os_error().unwrap_or(0)),
        }
    }

    #[cfg(unix)]
    pub fn verify_peer(
        &self,
        socket: &impl std::os::fd::AsRawFd,
        program: Program,
    ) -> Result<VerifiedCaller, Refusal<'static>> {
        self.verify_session(peer_pid(socket, program)?, program)
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(not(windows), derive(Copy, Eq, PartialEq))]
pub struct VerifiedCaller {
    identity: ProcessIdentity,
    #[cfg(windows)]
    process: std::sync::Arc<super::windows_job::ProcessHandle>,
    #[cfg(windows)]
    job: std::sync::Arc<super::windows_job::WindowsJob>,
}

impl VerifiedCaller {
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Compare the running image, not argv[0], a basename, or the peer's message. This
    /// says what the process runs now. The connection can be in other hands by then, and
    /// the program can run code that the command gave it.
    pub fn verify_image(
        &self,
        binary: &TrustedBinary,
        program: Program,
    ) -> Result<(), Refusal<'static>> {
        #[cfg(windows)]
        {
            if !self.job.is_active()
                || self.process.identity().ok() != Some(self.identity)
                || super::trusted_binary::windows_process_image(&self.process.0).ok()
                    != Some(binary.identity())
                || self.process.identity().ok() != Some(self.identity)
                || !self.job.is_active()
            {
                return Err(unverified(program));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            if ProcessIdentity::of_pid(self.identity.pid, program)? != self.identity
                || running_image(self.identity.pid) != Some(binary.identity())
                || ProcessIdentity::of_pid(self.identity.pid, program)? != self.identity
            {
                return Err(unverified(program));
            }
            Ok(())
        }
    }

    /// Repeat the user, session membership and leader identity checks after
    /// approval, immediately before sending. The peer's birth identity is also
    /// pinned, so pid reuse cannot inherit a grant.
    pub fn recheck(&self, session: &CallSession, program: Program) -> Result<(), Refusal<'static>> {
        #[cfg(not(windows))]
        {
            self.recheck_with(session, program, &snapshot)
        }
        #[cfg(windows)]
        {
            if !self.job.is_active()
                || self.process.identity().ok() != Some(self.identity)
                || !session.job.contains(&self.process.0).unwrap_or(false)
                || ProcessIdentity::of_pid(self.identity.pid, program)? != self.identity
                || !self.job.is_active()
            {
                return Err(unverified(program));
            }
            Ok(())
        }
    }

    #[cfg(not(windows))]
    fn recheck_with(
        &self,
        session: &CallSession,
        program: Program,
        read: &impl Fn(u32) -> Option<Snapshot>,
    ) -> Result<(), Refusal<'static>> {
        let current = session.verify_session_with(self.identity.pid, program, read)?;
        if current.identity != self.identity {
            return Err(unverified(program));
        }
        Ok(())
    }
}

/// Read the connecting process id from the socket's kernel credentials. There
/// is intentionally no helper-message argument to this function.
#[cfg(unix)]
pub fn peer_pid(
    socket: &impl std::os::fd::AsRawFd,
    program: Program,
) -> Result<u32, Refusal<'static>> {
    #[cfg(target_os = "linux")]
    {
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: credentials and len are valid, sized output buffers.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if result == 0 && len as usize == std::mem::size_of_val(&credentials) {
            return positive_pid(credentials.pid).ok_or_else(|| unverified(program));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
        // SAFETY: pid and len are valid, sized output buffers.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if result == 0 && len as usize == std::mem::size_of_val(&pid) {
            return positive_pid(pid).ok_or_else(|| unverified(program));
        }
    }
    let _ = socket;
    Err(unverified(program))
}

#[cfg(not(windows))]
struct Snapshot {
    identity: ProcessIdentity,
    session: u32,
    uid: u32,
}

#[cfg(unix)]
fn positive_pid(pid: libc::pid_t) -> Option<u32> {
    u32::try_from(pid).ok().filter(|pid| *pid > 0)
}

#[cfg(target_os = "linux")]
fn snapshot(pid: u32) -> Option<Snapshot> {
    use std::os::unix::fs::MetadataExt;
    let os_pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let directory = format!("/proc/{pid}");
    let before = std::fs::read_to_string(format!("{directory}/stat")).ok()?;
    let (start_time, session) = linux_stat(&before)?;
    let uid = std::fs::metadata(&directory).ok()?.uid();
    // SAFETY: getsid only queries the kernel and accepts any positive pid.
    if positive_pid(unsafe { libc::getsid(os_pid) })? != session {
        return None;
    }
    let after = std::fs::read_to_string(format!("{directory}/stat")).ok()?;
    if linux_stat(&after)? != (start_time, session) {
        return None;
    }
    Some(Snapshot {
        identity: ProcessIdentity { pid, start_time },
        session,
        uid,
    })
}

#[cfg(target_os = "linux")]
fn linux_stat(stat: &str) -> Option<(u64, u32)> {
    let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    let session = fields.clone().nth(2)?.parse().ok()?;
    let start_time = fields.nth(18)?.parse().ok()?;
    Some((start_time, session))
}

#[cfg(target_os = "macos")]
fn snapshot(pid: u32) -> Option<Snapshot> {
    use libproc::bsd_info::BSDInfo;
    use libproc::proc_pid::pidinfo;
    let os_pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let before = pidinfo::<BSDInfo>(os_pid, 0).ok()?;
    if before.pbi_status == 5 {
        return None;
    }
    // SAFETY: getsid only queries the kernel and accepts any positive pid.
    let session = positive_pid(unsafe { libc::getsid(os_pid) })?;
    let after = pidinfo::<BSDInfo>(os_pid, 0).ok()?;
    if before.pbi_start_tvsec != after.pbi_start_tvsec
        || before.pbi_start_tvusec != after.pbi_start_tvusec
        || before.pbi_uid != after.pbi_uid
        || after.pbi_status == 5
        || positive_pid(unsafe { libc::getsid(os_pid) })? != session
    {
        return None;
    }
    Some(Snapshot {
        identity: ProcessIdentity {
            pid,
            start_time: before
                .pbi_start_tvsec
                .checked_mul(1_000_000)?
                .checked_add(before.pbi_start_tvusec)?,
        },
        session,
        uid: before.pbi_uid,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn snapshot(_pid: u32) -> Option<Snapshot> {
    None
}

#[cfg(not(windows))]
fn running_image(pid: u32) -> Option<super::trusted_binary::FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "linux")]
        let path = std::path::PathBuf::from(format!("/proc/{pid}/exe"));
        #[cfg(target_os = "macos")]
        let path = libproc::proc_pid::pidpath(i32::try_from(pid).ok()?).ok()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(target_os = "linux")]
            let metadata = std::fs::metadata(path).ok()?;
            // libproc 0.14 can query memory regions, but cannot directly identify
            // the kernel file object of the main executable on macOS. Selecting
            // a region needs a separately reviewed rule: the caller can create
            // other executable mappings that do not identify its main image.
            // Reject symlink substitution at the reported path, never follow it.
            #[cfg(target_os = "macos")]
            let metadata = std::fs::symlink_metadata(path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            return Some(super::trusted_binary::FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            });
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PROGRAM: Program = Program::Ssh;
    const CHILD_TEST: &str = "local_secret::caller::tests::caller_child_fixture";

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn caller_child_fixture() {
        let Some(path) = std::env::var_os("AFT_CALLER_TEST_SOCKET") else {
            return;
        };
        let mut socket = UnixStream::connect(path).unwrap();
        // Deliberately false wire identity: the server must use kernel credentials.
        socket.write_all(&u32::MAX.to_ne_bytes()).unwrap();
        let mut release = [0];
        let _ = socket.read_exact(&mut release);
    }

    struct Fixture {
        child: Child,
        socket: UnixStream,
        image: TrustedBinary,
        _storage: tempfile::TempDir,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn listener() -> (
        tempfile::TempDir,
        UnixListener,
        std::path::PathBuf,
        TrustedBinary,
    ) {
        let scratch = aft_base::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let storage = tempfile::Builder::new()
            .prefix("caller-")
            .tempdir_in(scratch)
            .unwrap();
        std::fs::set_permissions(storage.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let image = copy_fixture_image(
            &std::env::current_exe().unwrap(),
            &storage.path().join("caller-image"),
            storage.path(),
        );
        // A relative path fits Unix socket address limits in deeply nested worktrees.
        let path = std::path::Path::new("../../target/scratch")
            .join(storage.path().file_name().unwrap())
            .join("peer.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        (storage, listener, path, image)
    }

    fn accept(listener: UnixListener, child: &mut Child) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "fixture exited before connect"
                    );
                    assert!(Instant::now() < deadline, "fixture connection timed out");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        // On macOS an accepted socket is non-blocking like its listener.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut claimed_pid = [0; 4];
        socket.read_exact(&mut claimed_pid).unwrap();
        assert_eq!(u32::from_ne_bytes(claimed_pid), u32::MAX);
        socket
    }

    /// Starts `command`. Linux refuses to run a file while any process has it
    /// open for writing, and another test's fork can briefly inherit the
    /// handle that wrote this test's copy of the program.
    fn spawn(command: &mut Command) -> Child {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match command.spawn() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                started => return started.unwrap(),
            }
        }
    }

    fn child_command(socket: &std::path::Path, image: &TrustedBinary) -> Command {
        let mut command = Command::new(image.path());
        command
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .arg0("/bin/sh")
            .env("AFT_CALLER_TEST_SOCKET", socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        command
    }

    fn new_session(command: &mut Command) {
        // SAFETY: the child only makes an async-signal-safe setsid call here.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    fn fixture(in_new_session: bool) -> Fixture {
        let (storage, listener, path, image) = listener();
        let mut command = child_command(&path, &image);
        if in_new_session {
            new_session(&mut command);
        }
        let mut child = spawn(&mut command);
        let socket = accept(listener, &mut child);
        Fixture {
            child,
            socket,
            image,
            _storage: storage,
        }
    }

    fn session(fixture: &Fixture) -> CallSession {
        let leader = ProcessIdentity::of_spawned(&fixture.child, PROGRAM).unwrap();
        CallSession::new(leader, uid(), PROGRAM).unwrap()
    }

    #[test]
    fn caller_fixture_image_secures_a_group_writable_source_without_changing_it() {
        let (storage, _listener, _path, _image) = listener();
        let anchor = super::super::trusted_binary::TestTrustAnchor::new(storage.path()).unwrap();
        let source = storage.path().join("group-writable-source");
        std::fs::copy(std::env::current_exe().unwrap(), &source).unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(
            super::super::trusted_binary::verify_path(&source, uid(), &[], PROGRAM),
            Err(unverified(PROGRAM))
        );
        assert_eq!(
            super::super::trusted_binary::verify_readonly_for_test(
                &source.canonicalize().unwrap(),
                uid(),
                PROGRAM,
                Some(&anchor),
            ),
            Err(unverified(PROGRAM))
        );
        let image = copy_fixture_image(
            &source,
            &storage.path().join("private-image"),
            storage.path(),
        );
        assert_eq!(
            super::super::trusted_binary::verify_path(image.path(), uid(), &[], PROGRAM),
            Err(unverified(PROGRAM))
        );
        assert_eq!(
            std::fs::metadata(image.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o775
        );
    }

    #[test]
    fn caller_accepts_own_process_and_kernel_pid_ignores_wire_claim() {
        let fixture = fixture(true);
        let session = session(&fixture);
        assert_eq!(
            peer_pid(&fixture.socket, PROGRAM).unwrap(),
            fixture.child.id()
        );
        let caller = session.verify_peer(&fixture.socket, PROGRAM).unwrap();
        assert_eq!(caller.identity(), session.leader());
        caller.verify_image(&fixture.image, PROGRAM).unwrap();
        caller.recheck(&session, PROGRAM).unwrap();
    }

    #[test]
    fn caller_refuses_a_real_child_outside_the_calls_session() {
        let inside = fixture(true);
        let outside = fixture(false);
        let session = session(&inside);
        assert_eq!(
            session.verify_peer(&outside.socket, PROGRAM),
            Err(unverified(PROGRAM))
        );
    }

    #[test]
    fn caller_accepts_session_leader_after_shell_exec_changes_its_image() {
        let (storage, listener, path, image) = listener();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf 'ready\\n'; read line; exec \"$0\" --exact \"$1\" --nocapture",
            ])
            .arg(image.path())
            .arg(CHILD_TEST)
            .env("AFT_CALLER_TEST_SOCKET", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        new_session(&mut command);
        let mut child = spawn(&mut command);
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        let leader = ProcessIdentity::of_spawned(&child, PROGRAM).unwrap();
        let session = CallSession::new(leader, uid(), PROGRAM).unwrap();
        let before_image = running_image(child.id()).unwrap();
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        let socket = accept(listener, &mut child);
        let fixture = Fixture {
            child,
            socket,
            image,
            _storage: storage,
        };
        assert_ne!(running_image(fixture.child.id()).unwrap(), before_image);
        let caller = session.verify_peer(&fixture.socket, PROGRAM).unwrap();
        assert_eq!(caller.identity(), leader);
        caller.verify_image(&fixture.image, PROGRAM).unwrap();
        caller.recheck(&session, PROGRAM).unwrap();
    }

    #[test]
    fn caller_running_image_is_not_an_executable_name_or_matching_argv_zero() {
        let fixture = fixture(true);
        let caller = session(&fixture)
            .verify_peer(&fixture.socket, PROGRAM)
            .unwrap();
        let shell = super::super::trusted_binary::verify_readonly_for_test(
            std::path::Path::new("/bin/sh"),
            uid(),
            PROGRAM,
            None,
        )
        .unwrap();
        assert_eq!(
            caller.verify_image(&shell, PROGRAM),
            Err(unverified(PROGRAM))
        );
        let trusted = &fixture.image;
        caller.verify_image(trusted, PROGRAM).unwrap();
    }

    #[test]
    fn caller_refuses_image_path_replaced_with_a_trusted_binary_symlink() {
        use std::os::unix::fs::symlink;

        let (storage, listener, socket_path, original) = listener();
        let image = original.path().to_owned();
        let trusted = super::super::trusted_binary::verify_readonly_for_test(
            std::path::Path::new("/bin/sh"),
            uid(),
            PROGRAM,
            None,
        )
        .unwrap();
        let mut command = Command::new(&image);
        command
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env("AFT_CALLER_TEST_SOCKET", socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        new_session(&mut command);
        let mut child = spawn(&mut command);
        // Wait until the copied program is running, not still starting its loader.
        let socket = accept(listener, &mut child);
        let fixture = Fixture {
            child,
            socket,
            image: original.clone(),
            _storage: storage,
        };
        let identity = ProcessIdentity::of_spawned(&fixture.child, PROGRAM).unwrap();
        let session = CallSession::new(identity, uid(), PROGRAM).unwrap();
        let caller = session.verify_peer(&fixture.socket, PROGRAM).unwrap();
        caller.verify_image(&original, PROGRAM).unwrap();
        std::fs::rename(&image, fixture._storage.path().join("running-image")).unwrap();
        symlink(trusted.path(), &image).unwrap();
        assert_eq!(
            caller.verify_image(&trusted, PROGRAM),
            Err(unverified(PROGRAM))
        );
        caller.recheck(&session, PROGRAM).unwrap();
    }

    #[test]
    fn caller_accepts_a_real_descendant_in_the_calls_session() {
        let (storage, listener, path, image) = listener();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "\"$0\" --exact \"$1\" --nocapture & wait"])
            .arg(image.path())
            .arg(CHILD_TEST)
            .env("AFT_CALLER_TEST_SOCKET", path)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        new_session(&mut command);
        let mut child = spawn(&mut command);
        let socket = accept(listener, &mut child);
        let mut fixture = Fixture {
            child,
            socket,
            image,
            _storage: storage,
        };
        let session = session(&fixture);
        let caller = session.verify_peer(&fixture.socket, PROGRAM).unwrap();
        assert_ne!(caller.identity().pid, session.leader.pid);
        caller.verify_image(&fixture.image, PROGRAM).unwrap();
        caller.recheck(&session, PROGRAM).unwrap();
        // Let the descendant exit before the leader is reaped by Fixture::drop.
        fixture.socket.shutdown(std::net::Shutdown::Both).unwrap();
        fixture.child.wait().unwrap();
    }

    #[test]
    fn caller_recheck_refuses_exit_and_simulated_pid_reuse() {
        let mut fixture = fixture(true);
        let session = session(&fixture);
        let caller = session.verify_peer(&fixture.socket, PROGRAM).unwrap();
        fixture.child.kill().unwrap();
        fixture.child.wait().unwrap();
        assert_eq!(caller.recheck(&session, PROGRAM), Err(unverified(PROGRAM)));
        // The OS cannot be asked to reuse a particular pid deterministically.
        // Model the kernel read after reuse with the same pid and a new birth.
        let reused = |pid| {
            Some(Snapshot {
                identity: ProcessIdentity {
                    pid,
                    start_time: session.leader.start_time + 1,
                },
                session: session.leader.pid,
                uid: uid(),
            })
        };
        assert_eq!(
            caller.recheck_with(&session, PROGRAM, &reused),
            Err(unverified(PROGRAM))
        );
    }

    #[test]
    fn caller_recheck_refuses_peer_reuse_user_change_and_session_change() {
        let fixture = fixture(true);
        let session = session(&fixture);
        let peer = ProcessIdentity {
            pid: session.leader.pid + 1,
            start_time: 12345,
        };
        let read = |pid| {
            Some(Snapshot {
                identity: if pid == peer.pid {
                    peer
                } else {
                    session.leader
                },
                session: session.leader.pid,
                uid: uid(),
            })
        };
        let caller = session
            .verify_session_with(peer.pid, PROGRAM, &read)
            .unwrap();
        for change in ["birth", "user", "session", "vanished", "leader_pid"] {
            let changed = |pid| {
                let mut value = read(pid)?;
                if pid == peer.pid {
                    match change {
                        "birth" => value.identity.start_time += 1,
                        "user" => value.uid = uid().wrapping_add(1),
                        "session" => value.session += 1,
                        "vanished" => return None,
                        _ => {}
                    }
                } else if change == "leader_pid" {
                    value.identity.pid += 1;
                }
                Some(value)
            };
            assert_eq!(
                caller.recheck_with(&session, PROGRAM, &changed),
                Err(unverified(PROGRAM)),
                "{change}"
            );
        }
    }

    #[test]
    fn caller_refuses_missing_invalid_or_zombie_processes() {
        for pid in [0, u32::MAX] {
            assert_eq!(
                ProcessIdentity::of_pid(pid, PROGRAM),
                Err(unverified(PROGRAM))
            );
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                linux_stat(
                    "42 (space ) in name) S 1 42 42 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 98765 0"
                ),
                Some((98765, 42))
            );
            assert!(linux_stat("1 (name with ) parentheses) Z 0 1 1").is_none());
            assert!(linux_stat("malformed").is_none());
        }
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub(super) fn copy_fixture_image(
    source: &std::path::Path,
    path: &std::path::Path,
    private_directory: &std::path::Path,
) -> TrustedBinary {
    use std::os::unix::fs::PermissionsExt;
    // Cargo's executable can be group-writable under umask 002. Copying
    // preserves that mode, so secure a private image without changing the
    // shared build artifact or weakening the caller's trust checks.
    assert!(
        !path.exists(),
        "the caller fixture must use a fresh image path"
    );
    std::fs::copy(source, path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = path.canonicalize().unwrap();
    #[cfg(target_os = "macos")]
    {
        // Re-sign only the private copy: Darwin can reject its copied code
        // signature before the fixture reaches the socket handshake.
        let signed = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            signed.status.success(),
            "private caller image signing failed: {signed:?}"
        );
    }
    let anchor = super::trusted_binary::TestTrustAnchor::new(private_directory).unwrap();
    super::trusted_binary::verify_readonly_for_test(
        &path,
        unsafe { libc::geteuid() },
        Program::Ssh,
        Some(&anchor),
    )
    .unwrap()
}

#[cfg(windows)]
fn tcp_peer_pid(
    client: Option<std::net::SocketAddr>,
    server: Option<std::net::SocketAddr>,
) -> Option<u32> {
    use windows_sys::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
        },
        Networking::WinSock::AF_INET,
    };
    let (std::net::SocketAddr::V4(server), std::net::SocketAddr::V4(client)) = (server?, client?)
    else {
        return None;
    };
    if !server.ip().is_loopback() || !client.ip().is_loopback() {
        return None;
    }
    let mut size = 0;
    if unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    } != ERROR_INSUFFICIENT_BUFFER
    {
        return None;
    }
    let mut table = vec![0u32; (size as usize).div_ceil(4)];
    if unsafe {
        GetExtendedTcpTable(
            table.as_mut_ptr().cast(),
            &mut size,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    } != 0
    {
        return None;
    }
    let count = *table.first()? as usize;
    let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    if 4usize.checked_add(count.checked_mul(row_size)?)? > size as usize {
        return None;
    }
    let rows = unsafe {
        std::slice::from_raw_parts(table.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), count)
    };
    rows.iter()
        .find(|row| {
            row.dwLocalAddr == u32::from_ne_bytes(client.ip().octets())
                && row.dwRemoteAddr == u32::from_ne_bytes(server.ip().octets())
                && row.dwLocalPort == u32::from(client.port().to_be())
                && row.dwRemotePort == u32::from(server.port().to_be())
        })
        .map(|row| row.dwOwningPid)
}

#[cfg(all(test, windows))]
mod windows_confinement {
    use super::*;
    use std::{os::windows::process::CommandExt, process::Command, sync::Arc};

    #[test]
    fn windows_confinement_creation_time_mismatch_refuses_reused_pid() {
        let job = Arc::new(super::super::windows_job::WindowsJob::new().unwrap());
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"])
            .creation_flags(
                windows_sys::Win32::System::Threading::CREATE_SUSPENDED
                    | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
            )
            .spawn()
            .unwrap();
        job.assign_and_resume(&mut child).unwrap();
        let identity = ProcessIdentity::of_pid(child.id(), Program::Git).unwrap();
        let session = CallSession::with_job(identity, job, Program::Git).unwrap();
        let mut caller = session.verify_session(child.id(), Program::Git).unwrap();
        caller.recheck(&session, Program::Git).unwrap();
        // Model a pid returned again with a different recorded birth time. The
        // same held handle must not make a stale identity valid at delivery.
        caller.identity.start_time = caller.identity.start_time.wrapping_add(1);
        let refused = caller.recheck(&session, Program::Git).is_err();
        let _ = child.kill();
        let _ = child.wait();
        assert!(refused);
    }
}

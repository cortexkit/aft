use super::*;
use crate::{
    bash_background::output::FINAL_OUTPUT_CAP_BYTES, sandbox_profile::SandboxProfile,
    sandbox_spawn as native,
};
use std::{
    ffi::OsString,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{ExitStatus, Stdio},
};
use tokio::{
    io::{unix::AsyncFd, AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

static TOOL_DIRS: &[&str] = &[
    "/bin",
    "/usr/bin",
    "/lib",
    "/lib64",
    "/usr/lib",
    "/usr/lib64",
    "/usr/libexec",
    "/usr/share",
];

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = native::remove_provider_temp_layout(&self.0) {
            log::warn!("remote shell scratch cleanup: {error}");
        }
    }
}

#[doc(hidden)]
pub struct Start {
    launcher: PathBuf,
    scratch: Scratch,
    workdir: PathBuf,
    shell: PathBuf,
    command: String,
    profile: OsString,
    path: OsString,
}

pub fn prepare(
    ctx: &dyn SandboxHost,
    folder: &Path,
    workdir: PathBuf,
    command: String,
) -> Result<Start, String> {
    let launcher = crate::pinned_executable::path().map_err(|error| error.to_string())?;
    prepare_with_launcher(ctx, folder, workdir, command, launcher)
}

pub(crate) fn prepare_with_launcher(
    ctx: &dyn SandboxHost,
    folder: &Path,
    workdir: PathBuf,
    command: String,
    launcher: PathBuf,
) -> Result<Start, String> {
    let _config = ctx.pin_config();
    let os_error = |error: io::Error| error.to_string();
    let home = crate::production_storage::account_home().map_err(os_error)?;
    let env_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.clone());
    let launcher = launcher.canonicalize().map_err(os_error)?;
    let scratch = Scratch(native::create_provider_temp_layout().map_err(os_error)?);
    let shell = Path::new("/bin/bash").canonicalize().map_err(os_error)?;
    let mut reads = vec![folder.to_path_buf(), scratch.0.clone(), shell.clone()];
    reads.extend(
        TOOL_DIRS
            .iter()
            .map(PathBuf::from)
            .filter(|path| path.is_dir()),
    );
    reads.extend(
        [
            "/dev/null",
            "/dev/urandom",
            "/etc/ld.so.cache",
            "/etc/passwd",
            "/etc/group",
            "/etc/nsswitch.conf",
        ]
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| path.is_file() || path.starts_with("/dev") && path.exists()),
    );
    let policy = ctx
        .access_policy("")
        .map_err(|error| error.data.to_string())?;
    let mut writable_deny = policy.absolute_floor.clone();
    let mut private = policy.private_stores;
    private.deny.extend([
        ctx.storage_dir(),
        env_home.join(".local/share/cortexkit"),
        env_home.join(".local/state/cortexkit"),
    ]);
    private.read_allow.clear();
    private.write_allow.clear();
    private.read_files.clear();
    private.read_metadata_allow.clear();
    private.session_task_read_dir = None;
    let mut path = vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")];
    if ctx.config().github.shim {
        let dir = crate::pinned_executable::shims_dir(&ctx.storage_dir())
            .canonicalize()
            .map_err(os_error)?;
        let binary = dir.join("gh").canonicalize().map_err(os_error)?;
        if binary != launcher {
            return Err("remote shell needs the shim from the running AFT build".into());
        }
        // Only the installed shim is an exception to the private data floor.
        // macOS checks a program in an app folder against the folder's other files.
        let app = crate::pinned_executable::app_folder(&launcher);
        let shim: Vec<_> = [dir.clone(), binary].into_iter().chain(app).collect();
        private.read_allow.extend(shim.iter().cloned());
        writable_deny.extend(shim.iter().cloned());
        reads.extend(shim);
        path.insert(0, dir);
    }
    let mut profile = SandboxProfile::build(
        vec![folder.to_path_buf()],
        writable_deny,
        native::checkout_control_denies(folder, &native::resolve_git_policy(folder)?)?,
        reads,
        policy.absolute_floor,
        Vec::new(),
        Vec::new(),
        scratch.0.clone(),
    )
    .map_err(|error| error.to_string())?;
    profile.data_policy = private;
    native::add_credential_floor_with_account_home(
        &mut profile,
        &env_home,
        &home,
        &[folder.to_path_buf()],
    )?;
    let profile = profile
        .canonicalize_for_launch()
        .map_err(|error| error.to_string())?;
    Ok(Start {
        launcher,
        scratch,
        workdir,
        shell,
        command,
        profile: serde_json::to_string(&profile)
            .map_err(|error| error.to_string())?
            .into(),
        path: std::env::join_paths(path).map_err(|error| error.to_string())?,
    })
}

#[doc(hidden)]
pub struct Running {
    child: Child,
    scratch: Scratch,
    group: i32,
    failure: tokio::net::UnixStream,
    deadline: AsyncFd<OwnedFd>,
}

impl Start {
    #[doc(hidden)]
    pub fn start(self, timeout: Duration) -> Result<Running, String> {
        let result = (|| -> io::Result<Running> {
            // The hook below remaps the failure socket onto descriptor 3. Take the
            // fixed-target reservation first, so std's spawn-error channel cannot
            // sit on 3 and be closed by that remap in the child.
            native::reserve_fixed_child_fd_targets().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("reserve fixed child descriptor targets: {error}"),
                )
            })?;
            let (reader, writer) = UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            let failure = tokio::net::UnixStream::from_std(reader)?;
            let fd = writer.as_raw_fd();
            let mut command = Command::new(&self.launcher);
            command
                .args(["sandbox-launch", "--remote-strict", "--profile-json"])
                .arg(self.profile)
                .args(["--failure-fd", "3", "--"])
                .arg(self.shell)
                .args(["--noprofile", "--norc", "-c"])
                .arg(self.command)
                .current_dir(self.workdir)
                .env_clear()
                .env("PATH", self.path)
                .env("HOME", &self.scratch.0)
                .env("TMPDIR", &self.scratch.0)
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            // SAFETY: this closure calls only async-signal-safe descriptor and process syscalls.
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() < 0
                        || libc::dup2(fd, 3) < 0
                        || libc::fcntl(3, libc::F_SETFD, 0) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let deadline = deadline(timeout)?;
            let child = crate::process_spawn::spawn_tokio(&mut command)?;
            let group = child.id().expect("newly spawned child has a PID") as i32;
            Ok(Running {
                child,
                scratch: self.scratch,
                group,
                failure,
                deadline,
            })
        })();
        result.map_err(|error| error.to_string())
    }
}

impl Running {
    fn kill(&self) {
        // SAFETY: a negative PID addresses only the child's session leader's group.
        unsafe { libc::kill(-self.group, libc::SIGKILL) };
    }

    #[doc(hidden)]
    pub async fn wait(mut self, cancel: CancellationToken) -> Result<Output, String> {
        let stdout = self.child.stdout.take().expect("piped stdout");
        let stderr = self.child.stderr.take().expect("piped stderr");
        let mut out = Captured::default();
        let mut err = Captured::default();
        let (status, timed_out) = {
            let drain =
                async { tokio::try_join!(out.drain(stdout), err.drain(stderr)).map(|_| ()) };
            tokio::pin!(drain);
            let mut drained = false;
            let (status, timed_out) = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break (None, false),
                    expiry = self.deadline.readable() => {
                        let _expired = expiry.map_err(|error| error.to_string())?;
                        break (None, true);
                    },
                    status = self.child.wait() => break (Some(status), false),
                    result = &mut drain, if !drained => {
                        result.map_err(|error| error.to_string())?;
                        drained = true;
                    }
                }
            };
            self.kill();
            let status = match status {
                Some(status) => status,
                None => self.child.wait().await,
            }
            .map_err(|error| error.to_string())?;
            if !drained {
                tokio::time::timeout(Duration::from_secs(2), &mut drain)
                    .await
                    .map_err(|_| "remote shell output descriptors did not close".to_owned())?
                    .map_err(|error| error.to_string())?;
            }
            (status, timed_out)
        };
        let until = tokio::time::Instant::now() + Duration::from_secs(2);
        while !session_is_clean(self.group).map_err(|error| error.to_string())? {
            if tokio::time::Instant::now() >= until {
                return Err("remote shell process group did not stop".into());
            }
            self.kill();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut marker = [0; 1];
        if tokio::time::timeout(Duration::from_secs(2), self.failure.read(&mut marker))
            .await
            .map_err(|_| "remote shell failure channel did not close".to_owned())?
            .map_err(|error| error.to_string())?
            != 0
        {
            return Err("the native launcher refused to apply remote confinement".into());
        }
        self.group = 0;
        Ok(self.output(status, timed_out, out, err))
    }

    fn output(
        &self,
        status: ExitStatus,
        timed_out: bool,
        stdout: Captured,
        stderr: Captured,
    ) -> Output {
        let _scratch = &self.scratch;
        use std::os::unix::process::ExitStatusExt;
        Output {
            text: crate::bash_background::buffer::combine_streams(&stdout.text(), &stderr.text()),
            code: status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            timed_out,
        }
    }
}

fn deadline(timeout: Duration) -> io::Result<AsyncFd<OwnedFd>> {
    // BOOTTIME advances while suspended, unlike the default Tokio clock on Linux.
    let raw = unsafe {
        libc::timerfd_create(libc::CLOCK_BOOTTIME, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK)
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful timerfd_create returned a new owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let timer = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos().into(),
        },
    };
    if unsafe { libc::timerfd_settime(raw, 0, &timer, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    AsyncFd::new(fd)
}

/// Whether no live process is left in `session`.
///
/// A walk of `/proc` lists the process ids first and reads each process
/// afterwards, so it is not one snapshot. A process in the session can fork a
/// child after the ids were listed and exit before its own entry is read: the
/// walk then sees only an exited process while the child runs. A clean walk
/// is therefore not proof on its own, and the session counts as clean only
/// when two consecutive walks find no live process in it. No signal 0 probe
/// can stand in for the second walk: sent to the session's number, it reaches
/// only the leader's process group, not the rest of the session.
fn session_is_clean(session: i32) -> io::Result<bool> {
    Ok(session_walk_is_clean(session)? && session_walk_is_clean(session)?)
}

/// One walk of `/proc` for [`session_is_clean`].
fn session_walk_is_clean(session: i32) -> io::Result<bool> {
    let names = std::fs::read_dir("/proc")?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    #[cfg(test)]
    crate::bash_background::process::test_hooks::walk_enumerated();
    for name in names {
        if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let stat = match std::fs::read(std::path::Path::new("/proc").join(name).join("stat")) {
            Ok(stat) => stat,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        // A process name may itself contain spaces or parentheses.
        let end = stat
            .iter()
            .rposition(|byte| *byte == b')')
            .ok_or_else(|| io::Error::other("invalid /proc process stat"))?;
        let mut fields = stat[end + 1..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let state = fields.next();
        let id = fields
            .nth(2)
            .and_then(|field| std::str::from_utf8(field).ok())
            .and_then(|field| field.parse::<i32>().ok())
            .ok_or_else(|| io::Error::other("invalid /proc session id"))?;
        // An exited child may wait for its new parent to reap it, but no
        // instructions from the command can run in a zombie.
        if id == session && !matches!(state, Some(b"Z" | b"X")) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.group > 0 {
            self.kill();
        }
    }
}

#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    omitted: usize,
}
impl Captured {
    async fn drain(&mut self, mut source: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut chunk = [0; 4096];
        loop {
            let read = source.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            let retained = read.min(2 * FINAL_OUTPUT_CAP_BYTES - self.bytes.len());
            self.bytes.extend_from_slice(&chunk[..retained]);
            self.omitted = self.omitted.saturating_add(read - retained);
        }
    }
    fn text(self) -> String {
        let visible = aft_base::text_boundary::preserve_token_boundaries(
            &self.bytes,
            0..self.bytes.len().min(FINAL_OUTPUT_CAP_BYTES),
            FINAL_OUTPUT_CAP_BYTES,
        );
        let omitted = self
            .omitted
            .saturating_add(self.bytes.len() - visible.len());
        let text = String::from_utf8_lossy(&self.bytes[visible]);
        if omitted == 0 {
            text.into_owned()
        } else {
            format!("{text}\n[{omitted} more output bytes omitted]")
        }
    }
}

#[cfg(test)]
mod session_walk_tests {
    use super::session_is_clean;
    use crate::bash_background::process::{has_exited, test_hooks::with_walk_pause};
    use std::io::{BufRead, Write};
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// A walk of `/proc` lists the process ids before it reads them. Here the
    /// session's leader forks a child after the ids were listed and exits
    /// before its own entry is read, so the walk sees only an exited leader.
    /// The child still runs in the session, so the session is not clean.
    #[test]
    fn a_child_forked_during_the_walk_keeps_the_session_running() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "echo ready; read go; sleep 30 & echo $!; exit 0"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut leader = command.spawn().unwrap();
        let session = leader.id() as i32;
        let mut go = leader.stdin.take().unwrap();
        let mut output = std::io::BufReader::new(leader.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n", "the leader did not start");

        // While the walk is paused between listing and reading, let the
        // leader fork its child and exit; wait for the exit without reaping
        // it, so the leader reads as a zombie and its number stays taken.
        let forked = Arc::new(AtomicU32::new(0));
        let pause = {
            let forked = forked.clone();
            let leader_pid = leader.id();
            move || {
                go.write_all(b"go\n").unwrap();
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                let waited = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        leader_pid,
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                assert_eq!(waited, 0, "waiting for the leader to exit failed");
                let mut child = String::new();
                output.read_line(&mut child).unwrap();
                let child = child.trim().parse::<u32>().expect("the forked child's pid");
                forked.store(child, Ordering::SeqCst);
            }
        };
        let clean = with_walk_pause(pause, || session_is_clean(session));
        let child = forked.load(Ordering::SeqCst);
        let child_running =
            child != 0 && unsafe { libc::getsid(child as i32) } == session && !has_exited(child);
        // The child shares the leader's process group, so this stops it.
        unsafe { libc::kill(-session, libc::SIGKILL) };
        let _ = leader.wait();

        assert_ne!(child, 0, "the walk never paused");
        assert!(
            child_running,
            "the forked child should still run in the session"
        );
        assert!(
            !clean.unwrap(),
            "a session with a running process was taken as clean"
        );
    }
}

#[cfg(test)]
mod level_policy_tests {
    use super::*;
    use crate::sandbox_spawn::policy_fixture::SandboxFixture;

    #[test]
    fn sandbox_level_policy_prepared_remote_strict_keeps_keychains_and_narrow_grants() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("checkout");
        let unrelated = root.join("unrelated-grant");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        let denied = root.join("private-notes");
        let ctx = SandboxFixture::new(crate::config::Config {
            project_root: Some(folder.clone()),
            storage_dir: Some(root.join("store")),
            ..Default::default()
        });
        ctx.update_config(|config| {
            config.github.shim = false;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.sandbox.write_allow = vec![unrelated.clone()];
            config.sandbox.read_deny = vec![denied.clone()];
        });
        let start = prepare_with_launcher(
            &ctx,
            &folder,
            folder.clone(),
            "true".into(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let profile: SandboxProfile =
            serde_json::from_str(start.profile.to_str().unwrap()).unwrap();
        assert_eq!(profile.mode, crate::config::SandboxMode::Strict);
        assert_eq!(profile.writable_roots, [folder.clone()]);
        assert!(profile.writable_files.is_empty() && profile.cache_roots.is_empty());
        assert!(profile.data_policy.write_allow.is_empty());
        assert!(profile.data_policy.read_allow.is_empty());
        assert!(profile.read_allow.contains(&folder));
        assert!(profile.read_allow.contains(&profile.temp_dir));
        assert!(!profile.read_allow.contains(&unrelated));
        assert!(profile.read_deny.contains(&denied) && profile.write_deny.contains(&denied));
        let account = crate::production_storage::account_home().unwrap();
        let env_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| account.clone());
        for home in [account, env_home] {
            let keychains = home.join("Library/Keychains");
            assert!(
                profile.read_deny.contains(&keychains),
                "{}",
                keychains.display()
            );
            assert!(
                profile.write_deny.contains(&keychains),
                "{}",
                keychains.display()
            );
            assert!(!profile
                .read_allow
                .iter()
                .any(|grant| keychains.starts_with(grant) || grant.starts_with(&keychains)));
        }
    }
}

#[cfg(test)]
mod fixed_target_tests {
    use super::*;

    /// `Start::start` remaps its failure socket onto descriptor 3 in a
    /// `pre_exec` hook, so it must take the process-wide fixed-target
    /// reservation before it builds the command; otherwise std's spawn-error
    /// channel can sit on 3 and be closed by the remap in the child.
    ///
    /// The collision itself cannot be forced here: `start` holds its failure
    /// socket pair across the spawn, and std opens the stdio descriptors before
    /// the channel, so with a stable descriptor table both claim 3 first. Only
    /// another thread freeing 3 inside `Command::spawn` lets the channel reach
    /// it. This test therefore checks the reservation call: starting from a
    /// process where 3 and 4 are free and unreserved, one `start` must leave
    /// both reserved, and an exec failure must still surface as a spawn error.
    #[test]
    fn remote_start_reserves_fixed_child_fd_targets_before_spawning() {
        let name = format!(
            "{}::remote_start_reserves_fixed_child_fd_targets_before_spawning",
            module_path!().split_once("::").unwrap().1
        );
        if !crate::sandbox_spawn::tests::isolated_descriptor_test(&name) {
            return;
        }
        let is_free = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1;
        assert!(
            is_free(3) && is_free(4),
            "fds 3 and 4 must start free so an unreserved start leaves them free"
        );
        // The runtime and scratch layout open descriptors of their own. Park
        // placeholders on 3 and 4 while they are created so neither lands there.
        // Opens take the lowest free descriptor, and 0-2 are open in the harness.
        let placeholders: Vec<std::fs::File> = [3, 4]
            .into_iter()
            .map(|target| {
                let file = std::fs::File::open("/dev/null").unwrap();
                assert_eq!(file.as_raw_fd(), target, "placeholder landed elsewhere");
                file
            })
            .collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let scratch = Scratch(native::create_provider_temp_layout().unwrap());
        drop(placeholders);
        assert!(
            is_free(3) && is_free(4),
            "placeholders did not release 3 and 4"
        );
        assert!(native::reserved_fixed_child_fd_targets_for_test().is_empty());

        let _runtime = runtime.enter();
        let start = Start {
            launcher: PathBuf::from("/nonexistent/aft-remote-launcher-test"),
            scratch,
            workdir: PathBuf::from("/"),
            shell: PathBuf::from("/bin/bash"),
            command: "true".into(),
            profile: "{}".into(),
            path: "/usr/bin".into(),
        };
        let error = match start.start(Duration::from_secs(5)) {
            Ok(_) => panic!("a missing launcher must fail to spawn"),
            Err(error) => error,
        };
        assert!(
            error.contains("No such file or directory"),
            "exec failure must surface as a spawn error: {error}"
        );
        assert_eq!(native::reserved_fixed_child_fd_targets_for_test(), [3, 4]);
    }
}

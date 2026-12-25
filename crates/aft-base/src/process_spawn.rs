//! The only raw process-creation boundary. Never hold the spawn lock while waiting.
#![allow(clippy::disallowed_methods)]

use std::io;
use std::process::{Child, Command, ExitStatus, Output};

mod failure;
pub use failure::{
    format_spawn_failure, names_no_file_handles, NO_FILE_HANDLES, NO_FILE_HANDLES_CODE,
};

/// Proof that the caller's setup and process creation share one acquisition.
/// Constructible only by `with_spawn_lock`; use `spawn`, not `spawn_locked`,
/// while borrowing this guard because the macOS mutex is not reentrant.
pub struct HeldSpawnLock {
    #[cfg(target_os = "macos")]
    _guard: std::sync::MutexGuard<'static, ()>,
    #[cfg(not(target_os = "macos"))]
    _guard: (),
}

impl HeldSpawnLock {
    /// Create a child without acquiring the already-held spawn lock again.
    pub fn spawn(&mut self, command: &mut Command) -> io::Result<Child> {
        command.spawn()
    }
}

/// Serialize setup that opens sensitive pipes and the launch that consumes
/// them. Return the child from the callback before waiting, reading output, or
/// delivering a password; the lock remains held until the callback returns.
pub fn with_spawn_lock<T>(create: impl FnOnce(&mut HeldSpawnLock) -> T) -> T {
    // Pipes created without an atomic close-on-exec flag (macOS has no
    // `pipe2`) get it only afterwards; another thread's fork in between could
    // inherit an end of sudo's password pipe or a raw output pipe, so macOS
    // creates those pipes under this lock. Linux, Android and FreeBSD callers
    // must create such pipes with `pipe2(O_CLOEXEC)` instead, because the lock
    // is a no-op there. Windows handles are non-inheritable unless requested.
    #[cfg(target_os = "macos")]
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let mut held = HeldSpawnLock {
        #[cfg(target_os = "macos")]
        _guard: LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        #[cfg(not(target_os = "macos"))]
        _guard: (),
    };
    create(&mut held)
}

/// Process creation serialized with sudo's password-pipe setup on macOS.
pub trait CommandExt {
    fn spawn_locked(&mut self) -> io::Result<Child>;
    fn status_locked(&mut self) -> io::Result<ExitStatus>;
    /// Unlike `Command::output`, does not change stdio defaults. Callers must set
    /// stdin to null and stdout/stderr to piped, except for explicit overrides.
    fn output_locked(&mut self) -> io::Result<Output>;
}

impl CommandExt for Command {
    fn spawn_locked(&mut self) -> io::Result<Child> {
        with_spawn_lock(|held| held.spawn(self))
    }

    fn status_locked(&mut self) -> io::Result<ExitStatus> {
        self.spawn_locked()?.wait()
    }

    fn output_locked(&mut self) -> io::Result<Output> {
        self.spawn_locked()?.wait_with_output()
    }
}

/// Create an asynchronous child under the shared spawn lock, releasing it
/// before the caller awaits pipe I/O or process completion.
pub fn spawn_tokio(command: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
    with_spawn_lock(|_| command.spawn())
}

pub fn spawn_pty(
    slave: &dyn portable_pty::SlavePty,
    command: portable_pty::CommandBuilder,
) -> Result<Box<dyn portable_pty::Child + Send + Sync>, Box<dyn std::error::Error + Send + Sync>> {
    with_spawn_lock(|_| slave.spawn_command(command)).map_err(Into::into)
}

/// # Safety
/// All pointers must satisfy `libc::posix_spawn`'s requirements.
#[cfg(unix)]
pub unsafe fn posix_spawn(
    pid: *mut libc::pid_t,
    path: *const libc::c_char,
    actions: *const libc::posix_spawn_file_actions_t,
    attrs: *const libc::posix_spawnattr_t,
    argv: *const *mut libc::c_char,
    env: *const *mut libc::c_char,
) -> libc::c_int {
    with_spawn_lock(|_| unsafe { libc::posix_spawn(pid, path, actions, attrs, argv, env) })
}

/// Replace an already-forked child's image without re-locking the mutex it
/// inherited from the parent. A parent-pid check uses only async-signal-safe
/// `getpid`, returning EINVAL rather than panicking in a pre-exec hook.
///
/// # Safety
/// The caller must be in a child forked under the spawn lock, never the parent.
/// `attrs` must select SETEXEC, and all pointers must satisfy `libc::posix_spawn`.
#[cfg(target_os = "macos")]
pub unsafe fn exec_image_after_fork(
    parent_pid: libc::pid_t,
    pid: *mut libc::pid_t,
    path: *const libc::c_char,
    actions: *const libc::posix_spawn_file_actions_t,
    attrs: *const libc::posix_spawnattr_t,
    argv: *const *mut libc::c_char,
    env: *const *mut libc::c_char,
) -> libc::c_int {
    if unsafe { libc::getpid() } == parent_pid {
        return libc::EINVAL;
    }
    unsafe { libc::posix_spawn(pid, path, actions, attrs, argv, env) }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn process_spawn_output_preserves_closed_stdin_and_captured_streams() {
        fn command() -> Command {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "if read line; then exit 9; fi; printf stdout; printf stderr >&2",
            ]);
            command
        }
        let original = command().output().unwrap();
        let locked = command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output_locked()
            .unwrap();
        assert!(locked.status.success());
        assert_eq!(locked.status, original.status);
        assert_eq!(locked.stdout, b"stdout");
        assert_eq!(locked.stderr, b"stderr");
        assert_eq!(locked.stdout, original.stdout);
        assert_eq!(locked.stderr, original.stderr);
    }

    #[tokio::test]
    async fn process_spawn_tokio_preserves_piped_io_and_releases_lock_before_wait() {
        use tokio::io::AsyncWriteExt;

        let mut first = spawn_tokio(
            tokio::process::Command::new("sh")
                .args([
                    "-c",
                    "read -r line; printf '%s' \"$line\"; printf stderr >&2",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let mut second = spawn_tokio(
            tokio::process::Command::new("sh")
                .args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .unwrap();
        assert!(second.wait().await.unwrap().success());
        first
            .stdin
            .take()
            .unwrap()
            .write_all(b"pipe-data\n")
            .await
            .unwrap();
        let output = first.wait_with_output().await.unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"pipe-data");
        assert_eq!(output.stderr, b"stderr");
    }

    #[test]
    fn process_spawn_long_wait_does_not_block_second_creation() {
        for capture_output in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let started = directory.path().join("started");
            let release = directory.path().join("release");
            let child_started = started.clone();
            let child_release = release.clone();
            let first = std::thread::spawn(move || {
                let mut command = Command::new("sh");
                command
                    .args([
                        "-c",
                        "touch \"$1\"; while ! test -e \"$2\"; do sleep 0.02; done",
                        "sh",
                    ])
                    .arg(child_started)
                    .arg(child_release);
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if capture_output {
                    command.output_locked().unwrap().status
                } else {
                    command.status_locked().unwrap()
                }
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !started.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let (done, completion) = mpsc::channel();
            let second = std::thread::spawn(move || {
                let result = Command::new("sh").args(["-c", "exit 0"]).status_locked();
                done.send(result).unwrap();
            });
            let completed_before_release = completion.recv_timeout(Duration::from_secs(5));
            std::fs::write(&release, b"").unwrap();
            assert!(first.join().unwrap().success());
            second.join().unwrap();
            assert!(started.exists(), "first child did not start");
            assert!(completed_before_release
                .expect("wait held the spawn lock")
                .unwrap()
                .success());
        }
    }

    #[test]
    fn process_spawn_held_guard_creates_pipe_and_child() {
        let (child, mut writer) = with_spawn_lock(|held| {
            let (reader, writer) = std::io::pipe().unwrap();
            let child = held
                .spawn(
                    Command::new("sh")
                        .args(["-c", "read -r line; printf '%s' \"$line\""])
                        .stdin(reader)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped()),
                )
                .unwrap();
            (child, writer)
        });
        writer.write_all(b"pipe-data\n").unwrap();
        drop(writer);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"pipe-data");
        assert!(output.stderr.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_spawn_held_guard_excludes_concurrent_spawn_during_setup_and_creation() {
        let (entered, in_creation) = mpsc::channel();
        let (allow_spawn, start_spawn) = mpsc::channel();
        let (spawned, creation) = mpsc::channel();
        let (release, finish_setup) = mpsc::channel();
        let creator = std::thread::spawn(move || {
            with_spawn_lock(|held| {
                let (reader, writer) = std::io::pipe().unwrap();
                entered.send(()).unwrap();
                start_spawn.recv().unwrap();
                let child = held
                    .spawn(
                        Command::new("sh")
                            .args(["-c", "read -r line; printf '%s' \"$line\""])
                            .stdin(reader)
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped()),
                    )
                    .unwrap();
                spawned.send(()).unwrap();
                finish_setup.recv().unwrap();
                (child, writer)
            })
        });
        in_creation.recv().unwrap();
        let (attempting, attempted) = mpsc::channel();
        let (acquired, acquisition) = mpsc::channel();
        let contender = std::thread::spawn(move || {
            attempting.send(()).unwrap();
            let mut child = Command::new("sh")
                .args(["-c", "exit 0"])
                .spawn_locked()
                .unwrap();
            acquired.send(()).unwrap();
            assert!(child.wait().unwrap().success());
        });
        attempted.recv().unwrap();
        let blocked_during_setup = matches!(
            acquisition.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        allow_spawn.send(()).unwrap();
        creation
            .recv_timeout(Duration::from_secs(5))
            .expect("held spawn acquired the lock twice");
        let blocked_after_creation = matches!(
            acquisition.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        release.send(()).unwrap();
        let (child, mut writer) = creator.join().unwrap();
        writer.write_all(b"pipe-data\n").unwrap();
        drop(writer);
        let output = child.wait_with_output().unwrap();
        contender.join().unwrap();
        assert!(
            blocked_during_setup,
            "pipe setup did not hold sudo's spawn lock"
        );
        assert!(
            blocked_after_creation,
            "creation released the setup lock early"
        );
        assert!(output.status.success());
        assert_eq!(output.stdout, b"pipe-data");
    }
}

use std::{
    fs, io,
    process::{Child, Command},
};

pub(in crate::gh_shim) struct Snapshot {
    // Drop the temporary configuration before acting on a pending signal.
    dir: tempfile::TempDir,
    #[cfg(unix)]
    signals: Signals,
}

impl Snapshot {
    pub(in crate::gh_shim) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        let signals = Signals::register()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("aft-gh-config-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        // Never feed gh the caller's config.yml. It would parse aliases again
        // after we checked argv, and the original file can change in between.
        fs::write(dir.path().join("config.yml"), "aliases: {}\n")?;
        copy_hosts(&dir)?;
        Ok(Self {
            dir,
            #[cfg(unix)]
            signals,
        })
    }

    pub(in crate::gh_shim) fn configure(&self, command: &mut Command) {
        command.env("GH_CONFIG_DIR", self.dir.path());
    }

    pub(in crate::gh_shim) fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        #[cfg(unix)]
        if SIGNAL_STATE.load(Ordering::SeqCst) != SNAPSHOT_ACTIVE {
            return Err(io::ErrorKind::Interrupted.into());
        }
        command.spawn()
    }

    pub(in crate::gh_shim) fn forward_signals(&self, child: &Child, group: bool) {
        #[cfg(unix)]
        self.signals.forward(child, group);
        #[cfg(not(unix))]
        let _ = (child, group);
    }
}

fn copy_hosts(dir: &tempfile::TempDir) -> io::Result<()> {
    // Keep host usernames and file-stored credentials. Tokens in environment
    // variables and in the OS credential store still work in the child.
    let source = super::super::native_commands::config_dir().join("hosts.yml");
    let mut read = fs::OpenOptions::new();
    read.read(true);
    let mut write = fs::OpenOptions::new();
    write.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        read.custom_flags(libc::O_NONBLOCK);
        write.mode(0o600);
    }
    let mut hosts = match read.open(source) {
        Ok(hosts) if hosts.metadata()?.is_file() => hosts,
        Ok(_) => return Err(io::Error::other("gh hosts.yml is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    io::copy(&mut hosts, &mut write.open(dir.path().join("hosts.yml"))?)?;
    Ok(())
}

#[cfg(unix)]
use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex, MutexGuard, OnceLock,
    },
};

#[cfg(unix)]
const SNAPSHOT_ACTIVE: u8 = 1;
#[cfg(unix)]
const SIGNAL_BITS: [(i32, u8); 3] = [(libc::SIGINT, 2), (libc::SIGTERM, 4), (libc::SIGHUP, 8)];
#[cfg(unix)]
static SIGNAL_STATE: AtomicU8 = AtomicU8::new(0);

#[cfg(unix)]
struct Signals {
    _snapshot: MutexGuard<'static, ()>,
    forwarded: Cell<Option<i32>>,
}

#[cfg(unix)]
impl Signals {
    fn register() -> io::Result<Self> {
        static REGISTRATION: OnceLock<Result<(), i32>> = OnceLock::new();
        static SNAPSHOT: Mutex<()> = Mutex::new(());
        // Unregistering the last action leaves signal-hook's handler installed
        // with no action. Keep one handler per signal for the life of the shim.
        (*REGISTRATION.get_or_init(|| {
            for (signal, bit) in SIGNAL_BITS {
                // Only an atomic operation and _exit may run in the handler.
                unsafe {
                    signal_hook::low_level::register(signal, move || {
                        if SIGNAL_STATE.fetch_or(bit, Ordering::SeqCst) & SNAPSHOT_ACTIVE == 0 {
                            signal_hook::low_level::exit(128 + signal);
                        }
                    })
                }
                .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
            }
            Ok(())
        }))
        .map_err(io::Error::from_raw_os_error)?;

        let snapshot = SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner());
        // A signal caught while idle marks the state before exiting, so a
        // concurrent launch cannot start building a snapshot in that window.
        if let Err(pending) =
            SIGNAL_STATE.compare_exchange(0, SNAPSHOT_ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
        {
            let signal = pending_signal(pending).expect("an idle signal set a pending bit");
            signal_hook::low_level::exit(128 + signal);
        }
        Ok(Self {
            _snapshot: snapshot,
            forwarded: Cell::new(None),
        })
    }

    fn forward(&self, child: &Child, group: bool) {
        let pending = SIGNAL_STATE.fetch_and(SNAPSHOT_ACTIVE, Ordering::SeqCst);
        let pid = child.id() as i32;
        for (signal, bit) in SIGNAL_BITS {
            if pending & bit != 0 {
                self.forwarded.set(self.forwarded.get().or(Some(signal)));
                // The caller still owns the unreaped child, so its PID cannot
                // be reused. Preflight children have a separate process group.
                unsafe { libc::kill(if group { -pid } else { pid }, signal) };
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Signals {
    fn drop(&mut self) {
        let pending = SIGNAL_STATE.swap(0, Ordering::SeqCst);
        // A preflight child can catch a signal and still exit successfully.
        // Cancellation must not let the shim continue to the next request.
        if let Some(signal) = self.forwarded.get().or_else(|| pending_signal(pending)) {
            signal_hook::low_level::exit(128 + signal);
        }
    }
}

#[cfg(unix)]
fn pending_signal(pending: u8) -> Option<i32> {
    SIGNAL_BITS
        .into_iter()
        .find_map(|(signal, bit)| (pending & bit != 0).then_some(signal))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt, time::Duration};

    #[test]
    fn snapshot_sigint_cancels_between_snapshots_and_reaches_child() {
        const MODE: &str = "AFT_TEST_GH_SNAPSHOT_SIGINT";
        let exe = std::env::current_exe().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::snapshot_sigint_cancels_between_snapshots_and_reaches_child");
        let command = |mode: &str| {
            let mut command = Command::new(&exe);
            command
                .args(["--exact", &name, "--nocapture"])
                .env(MODE, mode);
            command
        };

        // Run in subprocesses so the test harness does not receive SIGINT.
        match std::env::var(MODE).as_deref() {
            Ok("child") => {
                assert_eq!(unsafe { libc::kill(libc::getppid(), libc::SIGINT) }, 0);
                std::thread::sleep(Duration::from_secs(3));
                panic!("the shim did not forward SIGINT");
            }
            Ok(mode) => {
                drop(Snapshot::new().unwrap());
                if mode == "between" {
                    assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                    eprintln!("SIGINT returned between snapshots");
                }
                let snapshot = Snapshot::new().unwrap();
                match mode {
                    "forward" => {
                        let mut command = command("child");
                        snapshot.configure(&mut command);
                        let status =
                            super::super::wait_with_snapshot(&mut command, &snapshot).unwrap();
                        assert_eq!(status.signal(), Some(libc::SIGINT));
                        eprintln!("child received SIGINT");
                    }
                    "before-spawn" => {
                        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                        let mut command =
                            Command::new(snapshot.dir.path().join("not-an-executable"));
                        let error = snapshot.spawn(&mut command).unwrap_err();
                        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                        eprintln!("cancelled before spawn");
                    }
                    _ => panic!("unexpected snapshot test mode: {mode}"),
                }
                drop(snapshot);
                panic!("SIGINT did not terminate the shim");
            }
            Err(_) => {
                let tmp = tempfile::tempdir().unwrap();
                for mode in ["forward", "between", "before-spawn"] {
                    let output = command(mode)
                        .env("TMPDIR", tmp.path())
                        .env("GH_CONFIG_DIR", tmp.path())
                        .output()
                        .unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(128 + libc::SIGINT),
                        "{mode}: {output:?}"
                    );
                    assert!(fs::read_dir(tmp.path()).unwrap().next().is_none(), "{mode}");
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    match mode {
                        "forward" => {
                            assert!(stderr.contains("child received SIGINT"), "{output:?}")
                        }
                        "before-spawn" => {
                            assert!(stderr.contains("cancelled before spawn"), "{output:?}")
                        }
                        _ => assert!(
                            !stderr.contains("SIGINT returned between snapshots"),
                            "{output:?}"
                        ),
                    }
                }
            }
        }
    }
}

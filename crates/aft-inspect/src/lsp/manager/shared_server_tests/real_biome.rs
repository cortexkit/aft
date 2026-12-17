use super::*;
use serde_json::{json, Value};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

struct Rage;

impl lsp_types::request::Request for Rage {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "biome/rage";
}

fn rage(client: &mut LspClient) -> bool {
    let response = client
        .send_request_with_timeout::<Rage>(json!({}), WAIT)
        .unwrap();
    response["entries"].as_array().unwrap().iter().any(|entry| {
        entry.get("markup").is_some_and(|markup| {
            markup
                .to_string()
                .contains("Other Active Server Workspaces:")
        })
    })
}

// Reap only the daemon recorded by each test. Serialize the ignored cases
// because Linux's subreaper flag is process-wide.
static SUBREAPER_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

struct Subreaper(libc::c_int);

impl Subreaper {
    fn enable() -> Self {
        let mut previous: libc::c_int = 0;
        // SAFETY: the kernel writes an int into `previous`.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut previous) },
            0
        );
        // SAFETY: the kernel reads a boolean integer, not a pointer.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        Self(previous)
    }
}

impl Drop for Subreaper {
    fn drop(&mut self) {
        // SAFETY: restore the boolean read in `enable`.
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, self.0, 0, 0, 0) };
    }
}

struct Daemon {
    pid: libc::pid_t,
    fd: OwnedFd,
}

impl Daemon {
    fn exited(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut poll_fd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // SAFETY: poll_fd is an initialized single-element array for poll.
            let result =
                unsafe { libc::poll(&mut poll_fd, 1, remaining.as_millis() as libc::c_int) };
            match result {
                0 => return false,
                1 => return poll_fd.revents & libc::POLLIN != 0,
                _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
                _ => panic!("pidfd poll failed: {}", io::Error::last_os_error()),
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.exited(Duration::ZERO) {
            // SAFETY: the pidfd can only refer to this test's recorded daemon,
            // even if its numeric PID has been reused.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
        }
        if self.exited(WAIT) {
            // SAFETY: wait only for the daemon created by this test, and only
            // after exit. A PID reused by another process cannot be signaled.
            unsafe { libc::waitpid(self.pid, std::ptr::null_mut(), libc::WNOHANG) };
        }
    }
}

struct BiomeFixture {
    _temp: tempfile::TempDir,
    binary: PathBuf,
    project: PathBuf,
    cache: PathBuf,
    daemon: Option<Daemon>,
}

impl BiomeFixture {
    fn new() -> Self {
        let binary = std::env::var_os("AFT_TEST_BIOME_BINARY")
            .expect("set AFT_TEST_BIOME_BINARY to the native Biome 2.5.1 executable");
        let binary = std::fs::canonicalize(binary).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(temp.path()).unwrap().join("project");
        let cache = project.with_file_name("cache");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(project.join("biome.json"), "{}").unwrap();
        Self {
            _temp: temp,
            binary,
            project,
            cache,
            daemon: None,
        }
    }

    fn start(&mut self, manager: &mut LspManager) -> LspClient {
        manager.override_binary(ServerKind::Biome, self.binary.clone());
        manager.set_extra_env("XDG_CACHE_HOME", self.cache.to_str().unwrap());
        let def = builtin_servers()
            .into_iter()
            .find(|def| def.kind == ServerKind::Biome)
            .unwrap();
        let client = manager
            .prepare_spawn(
                &def,
                &self.project,
                &self.project.join("a.js"),
                &Config::default(),
            )
            .unwrap_or_else(|_| panic!("could not prepare Biome"))
            .run(Some(WAIT))
            .unwrap_or_else(|_| panic!("could not initialize Biome"));
        if self.daemon.is_none() {
            self.daemon = Some(
                self.find_daemon()
                    .expect("could not find this test's Biome daemon"),
            );
        }
        client
    }

    fn find_daemon(&self) -> Option<Daemon> {
        let cache_env = [b"XDG_CACHE_HOME=", self.cache.as_os_str().as_bytes()].concat();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .find_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<libc::pid_t>().ok()?;
                let path = entry.path();
                if std::fs::read_link(path.join("cwd")).ok()? != self.project {
                    return None;
                }
                // SAFETY: pidfd_open returns a new file descriptor on success.
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                if fd < 0 {
                    return None;
                }
                // SAFETY: the successful pidfd_open above returned an owned descriptor.
                let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
                let has_field = |file, field: &[u8]| {
                    std::fs::read(path.join(file))
                        .ok()
                        .is_some_and(|bytes| bytes.split(|&b| b == 0).any(|part| part == field))
                };
                // Match both argv and the per-test cache so cleanup can never
                // target a pre-existing proxy or another test's daemon.
                if std::fs::read_link(path.join("exe")).ok()? == self.binary
                    && has_field("cmdline", b"__run_server")
                    && has_field("environ", &cache_env)
                {
                    Some(Daemon { pid, fd })
                } else {
                    None
                }
            })
    }
}

impl Drop for BiomeFixture {
    fn drop(&mut self) {
        // If initialize failed after starting a daemon, still clean up only
        // the process matching this fixture's private cache and project.
        drop(self.daemon.take().or_else(|| self.find_daemon()));
    }
}

#[test]
#[ignore = "needs a native Biome executable in AFT_TEST_BIOME_BINARY"]
fn real_biome_disconnect_keeps_the_other_proxy_working() {
    let _lock = SUBREAPER_LOCK.lock();
    let _subreaper = Subreaper::enable();
    let mut f = BiomeFixture::new();
    let (mut first, mut second) = (LspManager::new(), LspManager::new());
    let mut a = f.start(&mut first);
    let mut b = f.start(&mut second);
    rage(&mut a);
    assert!(rage(&mut b), "the two proxies did not share a daemon");

    first.insert_client_for_test(a);
    assert_eq!(first.shutdown_all().graceful, 1);
    let daemon = f.daemon.as_ref().unwrap();
    assert!(
        !daemon.exited(Duration::ZERO),
        "disconnect stopped the shared daemon"
    );
    let deadline = Instant::now() + WAIT;
    while rage(&mut b) {
        assert!(
            Instant::now() < deadline,
            "the daemon did not release the first workspace"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(b);
    assert!(
        daemon.exited(WAIT),
        "the last disconnect did not stop the daemon"
    );
}

#[test]
#[ignore = "needs a native Biome executable in AFT_TEST_BIOME_BINARY"]
fn real_biome_last_initialized_proxy_drop_reaps_the_daemon() {
    let _lock = SUBREAPER_LOCK.lock();
    let _subreaper = Subreaper::enable();
    let mut f = BiomeFixture::new();
    let mut manager = LspManager::new();
    let mut proxy = f.start(&mut manager);
    let pid = proxy.child_pid();
    assert!(
        !rage(&mut proxy),
        "the fixture unexpectedly shared a daemon"
    );
    drop(proxy);
    assert!(!crate::process_identity::is_process_alive(pid));
    assert!(
        f.daemon.as_ref().unwrap().exited(WAIT),
        "the last disconnect did not stop the daemon"
    );
}

#[test]
#[ignore = "needs a native Biome executable in AFT_TEST_BIOME_BINARY"]
fn real_biome_force_stopping_a_stuck_proxy_preserves_its_daemon() {
    use std::os::unix::process::ExitStatusExt;

    let _lock = SUBREAPER_LOCK.lock();
    let _subreaper = Subreaper::enable();
    let mut f = BiomeFixture::new();
    let (mut first, mut second) = (LspManager::new(), LspManager::new());
    let mut a = f.start(&mut first);
    let mut b = f.start(&mut second);
    // Request a response after acknowledging registration so we know the
    // daemon received the startup replies before we suspend the proxy.
    assert!(a.wait_for_biome_startup_registration(WAIT));
    rage(&mut a);
    assert!(rage(&mut b), "the two proxies did not share a daemon");

    // SAFETY: this test owns the live, unreaped child. Suspending it prevents
    // it from handling EOF and exercises signal escalation, not LSP shutdown.
    assert_eq!(
        unsafe { libc::kill(a.child_pid() as libc::pid_t, libc::SIGSTOP) },
        0
    );
    a.shutdown().unwrap();
    assert_eq!(a.child_exit_status().unwrap().signal(), Some(libc::SIGKILL));

    let daemon = f.daemon.as_ref().unwrap();
    assert!(
        !daemon.exited(Duration::ZERO),
        "the proxy kill hit the daemon"
    );
    rage(&mut b);
    drop(b);
    assert!(
        daemon.exited(WAIT),
        "the daemon did not exit on last disconnect"
    );
}

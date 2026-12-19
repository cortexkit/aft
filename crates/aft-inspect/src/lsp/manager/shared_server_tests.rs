use super::*;
use crate::lsp::registry::builtin_servers;

#[cfg(target_os = "linux")]
mod real_biome;

const WAIT: Duration = Duration::from_secs(30);
const STILL_WAITING: Duration = Duration::from_millis(200);

struct Fixture {
    root: tempfile::TempDir,
    def: ServerDef,
    manager: LspManager,
}

impl Fixture {
    fn new(kind: ServerKind) -> Self {
        let root = tempfile::tempdir().unwrap();
        let def = builtin_servers()
            .into_iter()
            .find(|def| def.kind == kind)
            .unwrap();
        let mut manager = LspManager::new();
        manager.override_binary(kind, crate::fake_lsp_test_helper::fake_server_binary());
        manager.set_extra_env(
            "AFT_FAKE_LSP_METHOD_LOG",
            root.path().join("methods").to_str().unwrap(),
        );
        Self { root, def, manager }
    }

    fn key(&self) -> ServerKey {
        ServerKey {
            kind: self.def.kind.clone(),
            root: self.root.path().to_path_buf(),
        }
    }

    fn start_ready(&mut self) -> LspClient {
        self.manager
            .prepare_spawn(
                &self.def,
                self.root.path(),
                &self.root.path().join("a.ts"),
                &Config::default(),
            )
            .unwrap_or_else(|_| panic!("could not prepare fake LSP"))
            .run(None)
            .unwrap_or_else(|_| panic!("could not start fake LSP"))
    }

    fn start_gated(&mut self) -> (u32, Receiver<()>) {
        let root = self.root.path();
        let signal = root.join("initialize.entered");
        self.manager
            .set_extra_env("AFT_FAKE_LSP_INIT_DELAY_SIGNAL", signal.to_str().unwrap());
        self.manager.set_extra_env(
            "AFT_FAKE_LSP_INIT_RELEASE_FILE",
            root.join("initialize.release").to_str().unwrap(),
        );
        let (pid_tx, pid_rx) = bounded(1);
        let (finished_tx, finished_rx) = bounded(1);
        self.manager.spawned_hook = Some(Arc::new(move |pid| pid_tx.send(pid).unwrap()));
        self.manager.startup_finished_hook = Some(Arc::new(move || finished_tx.send(()).unwrap()));
        let key = self.key();
        let start = self.manager.begin_file_server_start(
            &self.def,
            &key,
            &self.root.path().join("a.ts"),
            &Config::default(),
        );
        assert!(matches!(
            self.manager.launch_file_server_start(&key, start),
            ServerAttemptResult::InProgress { .. }
        ));
        let pid = pid_rx.recv_timeout(WAIT).unwrap();
        let deadline = Instant::now() + WAIT;
        while !signal.exists() {
            assert!(
                Instant::now() < deadline,
                "fake LSP never received initialize"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        (pid, finished_rx)
    }

    fn methods(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("methods"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn cancelled_shared_start_waits_for_the_in_flight_initialize_reply() {
    let mut f = Fixture::new(ServerKind::Biome);
    // Let the reader observe any stray `initialized` frame even when AFT
    // disconnects immediately after reading the reply.
    f.manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SIGTERM", "1");
    let (pid, finished) = f.start_gated();

    assert!(f.manager.quiesce().is_empty());
    assert_eq!(
        finished.recv_timeout(STILL_WAITING),
        Err(RecvTimeoutError::Timeout)
    );
    assert!(crate::process_identity::is_process_alive(pid));

    std::fs::write(f.root.path().join("initialize.release"), b"").unwrap();
    finished.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(!crate::process_identity::is_process_alive(pid));
    assert_eq!(f.methods(), ["initialize"]);
}

#[test]
fn process_exit_caps_the_initialize_wait_for_an_already_detached_proxy() {
    let mut f = Fixture::new(ServerKind::Biome);
    let (pid, finished) = f.start_gated();
    assert!(f.manager.quiesce().is_empty());
    assert_eq!(
        finished.recv_timeout(STILL_WAITING),
        Err(RecvTimeoutError::Timeout)
    );

    let started = Instant::now();
    let mut nominal_force_deadline = None;
    // Keep the real initialize cutoff. Give the fake server more time to be
    // reaped after disconnect so a slow exit doesn't trigger the force kill.
    let outcome = LspManager::shutdown_at_process_exit_with_wait(
        Vec::new(),
        f.manager.child_registry.clone(),
        started,
        |rx, until| {
            nominal_force_deadline.get_or_insert(until);
            rx.recv_deadline(started + Duration::from_secs(30))
        },
    );
    assert_eq!(
        nominal_force_deadline,
        Some(started + LSP_SHUTDOWN_ALL_BUDGET - LSP_FORCED_TERMINATION_RESERVE)
    );
    assert_eq!(outcome.graceful, 1, "{outcome:?}");
    assert_eq!(outcome.forced, 0, "{outcome:?}");
    // Without the process-exit cutoff, quiesce's 10 s initialize grace applies.
    assert!(
        outcome.elapsed < Duration::from_secs(5),
        "process exit did not shorten the initialize wait: {outcome:?}"
    );
    finished.recv_timeout(WAIT).unwrap();
    assert!(!crate::process_identity::is_process_alive(pid));
    assert_eq!(f.methods(), ["initialize"]);
}

#[test]
fn ready_shared_proxy_disconnects_without_a_protocol_shutdown() {
    let mut f = Fixture::new(ServerKind::Biome);
    let mut client = f.start_ready();
    let pid = client.child_pid();
    client.shutdown().unwrap();
    assert!(!crate::process_identity::is_process_alive(pid));
    assert!(f
        .methods()
        .iter()
        .all(|method| !matches!(method.as_str(), "shutdown" | "exit")));
}

#[test]
fn ready_shared_proxy_exits_on_stdin_eof() {
    let mut f = Fixture::new(ServerKind::Biome);
    // On Unix the fake proxy will only exit on EOF, not the SIGTERM that
    // ordinary process group shutdown sends before escalating to SIGKILL.
    f.manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SIGTERM", "1");
    let mut client = f.start_ready();
    client.shutdown().unwrap();
    let status = client.child_exit_status().expect("proxy was not reaped");
    assert!(status.success(), "proxy did not exit on EOF: {status}");
}

#[test]
fn ready_normal_server_still_receives_shutdown_then_exit() {
    let mut f = Fixture::new(ServerKind::Go);
    let mut client = f.start_ready();
    client.shutdown().unwrap();
    assert_eq!(
        f.methods(),
        ["initialize", "initialized", "shutdown", "exit"]
    );
}

#![allow(dead_code)]

#[allow(dead_code)]
pub mod executable_cache;
pub mod fake_lsp;
pub mod lsp_cache;
#[cfg(feature = "test-hooks")]
pub(crate) mod service_peer;
// The seeding hook is exported by aft-base only with test-hooks.
#[cfg(all(target_os = "linux", feature = "test-hooks"))]
pub(crate) mod subc_pin;
#[path = "../../src/test_gate.rs"]
pub mod test_gate;
mod timeout_forensics;

#[path = "../../src/test_env.rs"]
mod shared_test_env;

// Shared test helpers for integration tests.
//
// Provides `AftProcess` — a handle to a running aft-pipe binary with piped I/O —
// and `fixture_path` for resolving test fixture files.

#[cfg(not(feature = "stdin-loop"))]
compile_error!(
    "tests that use the stdin loop require --features stdin-loop (enabled by test-hooks)"
);

#[allow(unused_imports)]
pub(crate) use shared_test_env::{
    apply_hermetic_git_env, hermetic_git_env, hermetic_git_env_guard, process_env_lock,
    process_env_lock_is_available, without_storage_override, ProcessEnvLockGuard,
};

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Save the bots that Service Connections named, as the daemon leaves them for
/// the `gh` of its shells.
pub fn connect_gh_bots(state: &Path, bots: &[(&str, &str)]) {
    let owners: std::collections::BTreeMap<_, _> = bots.iter().copied().collect();
    let list = serde_json::json!({
        "format_version": 1,
        "generation": 1,
        "repositories": owners,
    });
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(state.join("gh-live-owners.json"), list.to_string()).unwrap();
}

/// The part of a fake `gh` that answers which name a repository has today: the
/// same. The shim asks this before it writes to a repository without a bot.
pub const GH_SAME_NAME: &str = "case \"$*\" in \"api repos/\"*\" --hostname github.com --jq .full_name\") echo \"${2#repos/}\"; exit 0 ;; esac\n";

/// What a checked route notes about the bots it was checked under. Without the
/// same note the shim doesn't use a saved route.
pub fn gh_owners_fingerprint(state: &Path) -> String {
    use sha2::Digest;

    let list = std::fs::read(state.join("gh-live-owners.json")).expect("connect the bots first");
    let list: serde_json::Value = serde_json::from_slice(&list).unwrap();
    let owners: std::collections::BTreeMap<String, String> =
        serde_json::from_value(list["repositories"].clone()).unwrap();
    let digest = sha2::Sha256::digest(serde_json::to_vec(&owners).unwrap());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Canonicalize a fixture root for Git path arguments. Git's Windows worktree
/// creation rejects verbatim local-drive paths, even though Rust accepts them.
pub fn canonical_git_path(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(rest) = canonical.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":\\" {
            return PathBuf::from(rest);
        }
    }
    canonical
}

/// Releases a shell fixture when its owning test scope unwinds.
///
/// Several integration fixtures keep a child shell behind a sentinel file.
/// Writing that file during unwinding lets the child exit before its temporary
/// directory is removed.
pub struct ReleaseOnDrop(pub PathBuf);

impl ReleaseOnDrop {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"release");
    }
}

pub fn shell_path(path: &Path) -> String {
    let rendered = path.to_string_lossy().replace('"', "\\\"");
    if cfg!(windows) {
        // Git Bash treats bare Windows backslashes as escapes.
        rendered.replace('\\', "/")
    } else {
        rendered
    }
}

pub fn hold_bash_until_release_command(
    marker: &Path,
    release: &Path,
    terminal_text: &str,
) -> String {
    // Exit if the fixture directory is removed during unwinding. The wall
    // clock backstop also bounds the command if the directory is left behind.
    let (m, r) = (shell_path(marker), shell_path(release));
    let f = shell_path(release.parent().expect("release file has a parent folder"));
    format!(
        "printf started > \"{m}\"; end=$(( $(date +%s) + 300 )); until [ -e \"{r}\" ] || [ ! -d \"{f}\" ] || [ \"$(date +%s)\" -ge \"$end\" ]; do sleep 0.05; done; if [ -e \"{r}\" ]; then printf '{terminal_text}\\n'; else printf 'gate-timeout\\n'; fi"
    )
}

thread_local! {
    static THREAD_SCRATCH_DIR: tempfile::TempDir = tempfile::Builder::new()
        .prefix("aft-test-scratch-")
        .tempdir()
        .expect("create per-test scratch dir");
}

/// A scratch directory private to the calling test's thread.
///
/// Use it instead of a fixed name under the OS temp dir: a fixed name is
/// shared with concurrent runs from other checkouts and is never cleaned up.
/// libtest runs each test on its own thread, so this directory is removed when
/// the test finishes.
pub fn thread_scratch_dir() -> PathBuf {
    THREAD_SCRATCH_DIR.with(|dir| dir.path().to_path_buf())
}
use std::process::{Child, Command, Stdio};
use std::sync::{
    mpsc::{self, Receiver, RecvTimeoutError},
    Arc, Mutex, Once,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(target_os = "macos")]
const EXECUTABLE_WARM_TIMEOUT: Duration = Duration::from_secs(120);
/// How many trailing stderr lines the exit-timeout panic keeps in memory for
/// the flake-queue forensics message. Mirrors the LSP client's stderr tail
/// (crates/aft/src/lsp/client.rs) so the two read identically.
const STDERR_TAIL_LINES: usize = 40;

static DISABLE_IN_PROCESS_FILE_WATCHER: Once = Once::new();
static DISABLE_IN_PROCESS_LSP_AUTO_INSTALL: Once = Once::new();

/// Disable the real OS watcher for any test that calls `handle_configure`
/// in-process. Those tests do not need a live FSEvents stream, and under heavy
/// macOS load `notify` can wedge forever while stopping an FSEvents watcher if
/// `fseventsd` is saturated.
///
/// Safety: the integration-binary helpers call this before they invoke
/// in-process `handle_configure`, so those code paths never install a real
/// watcher. Child-process tests remain safe because `spawn_inner()` always sets
/// `AFT_TEST_DISABLE_FILE_WATCHER` on the `Command`, and
/// `spawn_with_real_watcher_env()` explicitly overrides it back to `"0"` for
/// real-watcher children. We also verified that the `integration` binary has no
/// test asserting real-watcher behavior in-process; those tests live in the
/// `watcher_integration` binary or use spawned children.
#[allow(unused_unsafe)]
pub fn disable_in_process_file_watcher() {
    disable_in_process_lsp_auto_install();
    DISABLE_IN_PROCESS_FILE_WATCHER.call_once(|| unsafe {
        std::env::set_var("AFT_TEST_DISABLE_FILE_WATCHER", "1");
    });
}

/// Put fixture tools ahead of the host tools needed by their shebangs.
pub fn prepend_path(dirs: &[PathBuf]) -> std::ffi::OsString {
    let ambient = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(dirs.iter().cloned().chain(std::env::split_paths(&ambient)))
        .expect("join fixture PATH")
}

/// Keep in-process integration tests from installing servers or reaching the network.
#[allow(unused_unsafe)]
pub fn disable_in_process_lsp_auto_install() {
    DISABLE_IN_PROCESS_LSP_AUTO_INSTALL.call_once(|| unsafe {
        std::env::set_var("AFT_TEST_DISABLE_LSP_AUTO_INSTALL", "1");
    });
}

/// Whether a real `rust-analyzer` can run here. Tests that need one print
/// `SKIP <test>` and return when it cannot. A CI job that installs
/// rust-analyzer sets `AFT_TEST_REQUIRE_RUST_ANALYZER=1`, and then a missing
/// server fails the test instead: a skip there would hide lost coverage.
#[allow(dead_code)]
pub fn real_rust_analyzer_available(test: &str) -> bool {
    let available = std::process::Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !available {
        assert!(
            std::env::var_os("AFT_TEST_REQUIRE_RUST_ANALYZER").is_none(),
            "{test}: AFT_TEST_REQUIRE_RUST_ANALYZER is set but rust-analyzer does not run"
        );
        eprintln!("SKIP {test}: rust-analyzer is not installed (or rustup component unavailable)");
    }
    available
}

/// Pay macOS's first-exec assessment while a test fixture is still in setup.
///
/// Test fixtures frequently create a new executable inode and then invoke it
/// inside a short product timeout. macOS may assess that first execution long
/// after the file is written, so run the fixture once before the timed path.
/// Callers choose arguments that their fixture handles quickly and without
/// changing the assertion state; the helper always supplies closed stdin and
/// discards output and exit status.
///
/// The warm is advisory. On macOS the spawn runs in a worker thread and this
/// function returns after two minutes even if a security assessment is wedged.
/// Other platforms do nothing because they do not have this assessment delay.
pub fn warm_executable(path: &Path, args: &[&str]) {
    #[cfg(target_os = "macos")]
    {
        let path = path.to_path_buf();
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let (done_tx, done_rx) = mpsc::channel();

        let _ = std::thread::Builder::new()
            .name("aft-test-exec-warm".to_string())
            .spawn(move || {
                let result = (|| -> std::io::Result<()> {
                    let mut child = Command::new(path)
                        .args(args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()?;
                    let deadline = Instant::now() + EXECUTABLE_WARM_TIMEOUT;

                    loop {
                        match child.try_wait()? {
                            Some(_) => return Ok(()),
                            None if Instant::now() >= deadline => {
                                let _ = child.kill();
                                return Ok(());
                            }
                            None => std::thread::sleep(Duration::from_millis(10)),
                        }
                    }
                })();
                let _ = done_tx.send(result);
            });

        let _ = done_rx.recv_timeout(EXECUTABLE_WARM_TIMEOUT);
    }

    #[cfg(not(target_os = "macos"))]
    let _ = (path, args);
}

enum StdoutEvent {
    Json(serde_json::Value),
    Eof,
    IoError(String),
    ParseError { line: String, error: String },
}

/// A handle to a running aft process with piped I/O.
///
/// Uses a persistent `BufReader` over stdout so sequential reads
/// don't lose buffered data between calls.
pub struct AftProcess {
    child: Child,
    stdout_rx: Receiver<StdoutEvent>,
    stdout_eof: bool,
    pending_frames: VecDeque<serde_json::Value>,
    last_request: Option<String>,
    diag_enabled: bool,
    spawned_at: Instant,
    stdout_trace_log_path: Option<PathBuf>,
    stdout_trace_log: Option<Arc<Mutex<std::fs::File>>>,
    stdout_capture_thread: Option<JoinHandle<()>>,
    stderr_log_path: Option<PathBuf>,
    stderr_capture_thread: Option<JoinHandle<String>>,
    /// Rolling tail of the child's stderr, kept by the always-on drain thread
    /// so the exit-timeout panic can report what the child was saying right
    /// before it hung. Shared with the AFT_TEST_DIAG capture thread.
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    _cache_dir: tempfile::TempDir,
    /// When false (the default), every configure request this process sends
    /// has semantic indexing switched off unless the request's own user config
    /// already decides it. See [`AftProcess::opt_into_semantic`].
    semantic_opt_in: bool,
    preserve_status_bar: bool,
}

/// A test that drops its handle without `shutdown()` (including one that
/// panics) must not leave the child running: the per-process storage directory
/// is removed right after this runs, and a child still shutting down would
/// recreate it under the OS temp dir and leave it there. Close stdin so the
/// child exits normally, give it the usual shutdown window, then kill it.
/// Never panics, because this also runs while a failed test unwinds.
impl Drop for AftProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        drop(self.child.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                _ => return,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AftProcess {
    /// Keep the asynchronous status tail for tests of status-bar delivery itself.
    pub fn opt_into_status_bar(&mut self) -> &mut Self {
        self.preserve_status_bar = true;
        self
    }

    pub fn cache_dir(&self) -> &Path {
        self._cache_dir.path()
    }

    /// Keep semantic indexing at the product default (on) for this process.
    ///
    /// By default the harness switches semantic indexing off in every
    /// configure request, because loading ONNX Runtime and the MiniLM model in
    /// each of the ~600 spawned processes slows the suite and exercises a
    /// native dependency most tests do not need. Tests that exercise semantic
    /// search call this (or spawn through [`AftProcess::spawn_with_semantic`]).
    /// The model cache still points at this process's private temp directory.
    pub fn opt_into_semantic(&mut self) -> &mut Self {
        self.semantic_opt_in = true;
        self
    }

    /// Spawn with semantic indexing left at the product default.
    pub fn spawn_with_semantic() -> Self {
        let mut aft = Self::spawn_inner(&[]);
        aft.semantic_opt_in = true;
        aft
    }

    /// Spawn with extra environment variables and semantic indexing left at
    /// the product default.
    pub fn spawn_with_semantic_env(envs: &[(&str, &std::ffi::OsStr)]) -> Self {
        let mut aft = Self::spawn_inner(envs);
        aft.semantic_opt_in = true;
        aft
    }

    /// Apply the harness's default semantic setting to an outgoing request.
    ///
    /// Only configure requests change. The harness adds
    /// `indexes.semantic: false` to the request's user-tier config (creating
    /// that tier when absent) unless the test opted in, or the user doc
    /// already sets `indexes.semantic`.
    /// Requests that are not valid JSON, or whose user doc is not a JSON object,
    /// are sent unchanged.
    fn prepare_request(&self, request: &str) -> String {
        if self.semantic_opt_in {
            return request.to_string();
        }
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(request) else {
            return request.to_string();
        };
        if value.get("command").and_then(|command| command.as_str()) != Some("configure") {
            return request.to_string();
        }
        // Configure params arrive either at the top level or nested under
        // `params`, matching how the engine reads them.
        let params = match value.get_mut("params") {
            Some(params) if params.is_object() => params,
            _ => &mut value,
        };
        let Some(params) = params.as_object_mut() else {
            return request.to_string();
        };
        let tiers = params
            .entry("config")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        let Some(tiers) = tiers.as_array_mut() else {
            return request.to_string();
        };
        let user_index = tiers
            .iter()
            .position(|tier| tier.get("tier").and_then(|t| t.as_str()) == Some("user"));
        let Some(user_index) = user_index else {
            tiers.insert(
                0,
                user_config_tier(serde_json::json!({ "indexes": { "semantic": false } })),
            );
            return value.to_string();
        };
        let Some(doc_text) = tiers[user_index].get("doc").and_then(|doc| doc.as_str()) else {
            return request.to_string();
        };
        let Ok(serde_json::Value::Object(mut doc)) =
            serde_json::from_str::<serde_json::Value>(doc_text)
        else {
            return request.to_string();
        };
        if doc
            .get("indexes")
            .and_then(|indexes| indexes.get("semantic"))
            .is_some()
        {
            return request.to_string();
        }
        let indexes = doc
            .entry("indexes")
            .or_insert_with(|| serde_json::json!({}));
        let Some(indexes) = indexes.as_object_mut() else {
            return request.to_string();
        };
        indexes.insert("semantic".to_string(), serde_json::Value::Bool(false));
        tiers[user_index]["doc"] =
            serde_json::Value::String(serde_json::Value::Object(doc).to_string());
        value.to_string()
    }

    /// Spawn aft-pipe with piped stdin/stdout/stderr.
    /// Sets AFT_CACHE_DIR to a temp path so tests don't pollute the user's cache.
    pub fn spawn() -> Self {
        Self::spawn_inner(&[])
    }

    /// Spawn aft-pipe with additional environment variables.
    /// Stderr is captured in memory (for the exit-timeout panic message) but
    /// not echoed to the test process unless `AFT_TEST_DIAG=1` is set.
    pub fn spawn_with_env(envs: &[(&str, &std::ffi::OsStr)]) -> Self {
        Self::spawn_inner(envs)
    }

    /// Use a fixture-owned deployment path without changing the test runner's
    /// global binary override or sacrificing the normal isolated environment.
    pub fn spawn_binary_with_env(binary: &Path, envs: &[(&str, &std::ffi::OsStr)]) -> Self {
        Self::spawn_binary_inner(binary, envs, &[], None)
    }

    /// Spawn with stderr piped so tests can read it via `stderr_output()`.
    ///
    /// Stderr is now always piped (the drain thread keeps a rolling tail for
    /// the exit-timeout forensics message), so this is equivalent to
    /// `spawn()`; it is kept for existing call sites that read stderr back.
    pub fn spawn_with_stderr() -> Self {
        Self::spawn_inner(&[])
    }

    /// Spawn aft-pipe with a real OS file watcher installed on configure.
    ///
    /// The default `spawn*` constructors disable the watcher
    /// (`AFT_TEST_DISABLE_FILE_WATCHER=1`) so the ~600 integration spawns don't
    /// collectively swamp the macOS `fseventsd` daemon. Only tests that actually
    /// assert watcher-driven invalidation (mutate a file *outside* AFT's tools
    /// after configure, then expect the index/cache to update) need a real
    /// watcher; those use this constructor. It also enables synchronous watcher
    /// startup (`AFT_TEST_SYNC_FILE_WATCHER_START=1`) so a write right after
    /// configure can't race an un-attached watcher.
    pub fn spawn_with_real_watcher() -> Self {
        Self::spawn_with_real_watcher_env(&[])
    }

    /// Like `spawn_with_real_watcher` but with additional environment variables.
    pub fn spawn_with_real_watcher_env(envs: &[(&str, &std::ffi::OsStr)]) -> Self {
        let mut full: Vec<(&str, &std::ffi::OsStr)> = vec![
            ("AFT_TEST_DISABLE_FILE_WATCHER", std::ffi::OsStr::new("0")),
            (
                "AFT_TEST_SYNC_FILE_WATCHER_START",
                std::ffi::OsStr::new("1"),
            ),
        ];
        full.extend_from_slice(envs);
        Self::spawn_inner(&full)
    }

    fn spawn_inner(envs: &[(&str, &std::ffi::OsStr)]) -> Self {
        Self::spawn_inner_without(envs, &[])
    }

    /// Spawn with semantic indexing left at the product default, extra
    /// environment variables, and the named variables removed from the
    /// environment the child would otherwise inherit from the test process.
    pub fn spawn_with_semantic_env_without(
        envs: &[(&str, &std::ffi::OsStr)],
        removed: &[&str],
    ) -> Self {
        let mut aft = Self::spawn_inner_without(envs, removed);
        aft.semantic_opt_in = true;
        aft
    }

    fn spawn_inner_without(envs: &[(&str, &std::ffi::OsStr)], removed: &[&str]) -> Self {
        Self::spawn_inner_in(envs, removed, None)
    }

    /// Spawn aft-pipe with `cwd` as its working directory, so a test can
    /// tell paths resolved against the project root from ones resolved
    /// against the daemon's own working directory.
    #[allow(dead_code)] // Only some integration binaries move the daemon's cwd.
    pub fn spawn_in_dir(cwd: &Path) -> Self {
        Self::spawn_inner_in(&[], &[], Some(cwd))
    }

    fn spawn_inner_in(
        envs: &[(&str, &std::ffi::OsStr)],
        removed: &[&str],
        cwd: Option<&Path>,
    ) -> Self {
        let binary = aft_binary::aft_pipe_binary();
        Self::spawn_binary_inner(&binary, envs, removed, cwd)
    }

    fn spawn_binary_inner(
        binary: &Path,
        envs: &[(&str, &std::ffi::OsStr)],
        removed: &[&str],
        cwd: Option<&Path>,
    ) -> Self {
        let diag_enabled =
            std::env::var_os("AFT_TEST_DIAG").as_deref() == Some(std::ffi::OsStr::new("1"));
        let cache_dir = tempfile::tempdir().expect("create aft test cache dir");
        let home = cache_dir.path().join("home");
        let config = cache_dir.path().join("config");
        let data = cache_dir.path().join("data");
        let cache = cache_dir.path().join("cache");
        for directory in [&home, &config, &data, &cache] {
            std::fs::create_dir_all(directory).expect("create isolated host directory");
        }
        let mut command = Command::new(binary);
        command
            .envs(hermetic_git_env())
            // The child's retained cache root is authoritative. An outer
            // worker override would otherwise hide its fixture namespaces.
            // Explicit envs below may still select AFT_STORAGE_DIR themselves.
            .env_remove("AFT_STORAGE_DIR")
            .env("AFT_CACHE_DIR", cache_dir.path())
            .env("HOME",&home)
            .env("USERPROFILE",&home)
            .env("XDG_CONFIG_HOME",&config)
            .env("XDG_DATA_HOME",&data)
            .env("XDG_CACHE_HOME",&cache)
            // Keep the embedding model cache inside this process's temp
            // directory so no test reads or writes the real ~/.cache/fastembed.
            .env("FASTEMBED_CACHE_DIR", cache_dir.path().join("fastembed"))
            // Callgraph store cold build is pure-async in production (returns
            // `Building`, agent retries). Fixture projects are tiny (build in
            // ~100ms), so default the test harness to a large inline-wait window
            // so the first callgraph op resolves to `Ready` synchronously. A
            // failed build disconnects the channel and returns immediately, so
            // this never hangs. Lifecycle tests override it to "0" to exercise
            // the real Building -> drain -> Ready path.
            .env("AFT_CALLGRAPH_BUILD_WAIT_MS", "30000")
            // Keep the fast pre-15s semantic quiet window in tests: rigs that
            // assert watcher-driven semantic refresh would otherwise wait out
            // the production burst-coalescing window on every batch.
            .env("AFT_SEMANTIC_QUIET_WINDOW_MS", "50")
            // Disable the OS file watcher by default. ~600 integration spawns
            // each installing a recursive FsEventWatcher swamp the single macOS
            // fseventsd daemon, throttling event delivery and flaking the few
            // tests that wait on watcher-driven invalidation. Real-watcher tests
            // opt back in via spawn_with_real_watcher (which overrides this to
            // "0"). Explicit `envs` below can override it.
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            // Legacy integration fixtures live under the OS temp directory. Tests
            // for the production temp-path policy override this dedicated test hook.
            .env("AFT_TEST_ALLOW_TEMP_BACKUPS", "1")
            // Keep the child's PATH exactly what the test constructed. The
            // production login-shell probe + standard-dir enrichment would
            // re-add real tool dirs (e.g. /usr/local/bin on CI runners),
            // breaking tests that simulate missing formatters/checkers by
            // building an impoverished PATH.
            .env("AFT_TEST_RAW_PATH", "1")
            // Disable automatic LSP downloads by default so fixtures do not use the network.
            .env("AFT_TEST_DISABLE_LSP_AUTO_INSTALL", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Stderr is always piped. A drain thread (spawn_stderr_drain_thread)
            // keeps a rolling tail so the exit-timeout panic can report what
            // the child was doing right before it hung — the flake-queue
            // forensics this whole change exists for. Under AFT_TEST_DIAG=1 the
            // same drain also tees to a log file and the test process's stderr;
            // without DIAG the tail is still captured in memory for the panic
            // message, and stderr_output() reads it back from the buffer.
            .stderr(Stdio::piped());

        // Daemons launched by tests inherit the test runner's environment, and
        // their unsandboxed child processes inherit it in turn. Start them
        // without ambient credential-shaped variables unless a test explicitly
        // adds one below, so unrelated tests do not depend on CI credentials.
        for key in shared_test_env::secret_named_environment_keys(
            aft::log_redact::is_secret_environment_key,
        ) {
            command.env_remove(key);
        }

        // Hermetic Git config omits the runner's checkout trust. Fixture files
        // still belong to that checkout, which may be owned by another UID.
        // Trust only this exact repository, never arbitrary test repositories.
        let checkout = canonicalize_like_product(&cargo_manifest_dir().join("../.."));
        let checkout = checkout.to_string_lossy().replace('\\', "/");
        command.env(
            "GIT_CONFIG_PARAMETERS",
            format!("'safe.directory'='{}'", checkout.replace('\'', "'\\''")),
        );
        for (key, value) in envs {
            command.env(key, value);
        }
        for key in removed {
            command.env_remove(key);
        }
        command.env_remove("GITHUB_TOKEN");
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        assert_child_storage_isolated(&command);

        #[cfg(windows)]
        let mut child = {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match command.spawn() {
                    Ok(child) => break child,
                    // Windows Application Control can temporarily reject a freshly built
                    // test binary while its trust check is still in flight. Retry only that
                    // observable policy result; permanent policy failures still surface at
                    // the deadline and all other spawn errors fail immediately.
                    Err(error)
                        if error.raw_os_error() == Some(4551) && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(error) => panic!("failed to spawn aft binary: {error:?}"),
                }
            }
        };
        #[cfg(not(windows))]
        let mut child = command.spawn().expect("failed to spawn aft binary");
        let child_pid = child.id();

        let spawned_at = Instant::now();
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));

        let (stdout_trace_log_path, stdout_trace_log, stderr_log_path, stderr_capture_thread) =
            if diag_enabled {
                let target_tmpdir = test_target_tmpdir();
                std::fs::create_dir_all(&target_tmpdir).expect("create test target temp directory");

                let stdout_trace_log_path =
                    target_tmpdir.join(format!("aft-test-stdout-trace-{child_pid}.log"));
                let stdout_trace_log = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&stdout_trace_log_path)
                    .expect("open aft stdout trace log");
                let stdout_trace_log = Arc::new(Mutex::new(stdout_trace_log));

                let stderr_log_path =
                    target_tmpdir.join(format!("aft-test-stderr-{child_pid}.log"));
                let stderr = child.stderr.take().expect("stderr handle");
                // DIAG mode: tee to the log file + the test process's stderr
                // (existing behavior) AND feed the in-memory tail ring buffer
                // so the exit-timeout panic can quote it without reading a file.
                let stderr_capture_thread = Some(spawn_stderr_capture_thread(
                    stderr,
                    stderr_log_path.clone(),
                    Arc::clone(&stderr_tail),
                ));

                (
                    Some(stdout_trace_log_path),
                    Some(stdout_trace_log),
                    Some(stderr_log_path),
                    stderr_capture_thread,
                )
            } else {
                // Non-DIAG mode: stderr is still piped (so the exit-timeout
                // panic has a tail to quote), but it is NOT echoed to the test
                // process's stderr and NOT written to a log file — preserving
                // the "stderr is suppressed by default" contract that lets
                // ~600 integration spawns run without noisy interleaving. Only
                // the in-memory tail ring buffer is kept.
                let stderr = child.stderr.take().expect("stderr handle");
                let stderr_capture_thread = Some(spawn_stderr_tail_only_thread(
                    stderr,
                    Arc::clone(&stderr_tail),
                ));
                (None, None, None, stderr_capture_thread)
            };

        let stdout = child.stdout.take().expect("stdout handle");
        let (stdout_rx, stdout_capture_thread) =
            spawn_stdout_capture_thread(stdout, stdout_trace_log.clone(), spawned_at);

        AftProcess {
            child,
            stdout_rx,
            stdout_eof: false,
            pending_frames: VecDeque::new(),
            last_request: None,
            diag_enabled,
            spawned_at,
            stdout_trace_log_path,
            stdout_trace_log,
            stdout_capture_thread: Some(stdout_capture_thread),
            stderr_log_path,
            stderr_capture_thread,
            stderr_tail,
            _cache_dir: cache_dir,
            semantic_opt_in: false,
            preserve_status_bar: false,
        }
    }

    /// Send a raw line and read back the JSON response.
    pub fn send(&mut self, request: &str) -> serde_json::Value {
        self.send_with_timeout(request, DEFAULT_RESPONSE_TIMEOUT)
    }

    pub fn send_with_timeout(&mut self, request: &str, timeout: Duration) -> serde_json::Value {
        let request = self.prepare_request(request);
        self.last_request = Some(request.clone());
        let stdin = self.child.stdin.as_mut().expect("stdin handle");
        writeln!(stdin, "{}", request).expect("write to stdin");
        stdin.flush().expect("flush stdin");

        let request_id = serde_json::from_str::<serde_json::Value>(&request)
            .ok()
            .and_then(|value| value["id"].as_str().map(str::to_string));
        loop {
            let value = self.read_json_line_timeout(timeout, "response line");
            if value.get("type").is_some() && value.get("id").is_none() {
                self.pending_frames.push_back(value);
                continue;
            }
            if request_id
                .as_deref()
                .is_none_or(|request_id| value["id"] == request_id)
            {
                return value;
            }
            return value;
        }
    }

    /// Read the next JSON line from stdout without writing a request first.
    pub fn read_next(&mut self) -> serde_json::Value {
        if let Some(value) = self.pending_frames.pop_front() {
            return value;
        }
        self.read_json_line()
    }

    /// Try to read one JSON line from stdout within a short timeout.
    pub fn try_read_next_timeout(
        &mut self,
        timeout: std::time::Duration,
    ) -> Option<serde_json::Value> {
        if let Some(value) = self.pending_frames.pop_front() {
            return Some(value);
        }

        if self.stdout_eof {
            return None;
        }

        match self.stdout_rx.recv_timeout(timeout) {
            Ok(StdoutEvent::Json(value)) => Some(self.reply_body(value)),
            Ok(StdoutEvent::Eof) => {
                self.stdout_eof = true;
                None
            }
            Ok(StdoutEvent::IoError(error)) => panic!("read from stdout: {error}"),
            Ok(StdoutEvent::ParseError { line, error }) => {
                panic!("parse response JSON: {error}; line: {line}")
            }
            Err(RecvTimeoutError::Timeout) => {
                self.trace_event(&format!(
                    "STDOUT_POLL_TIMEOUT (no data within {}ms)",
                    timeout.as_millis()
                ));
                None
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.stdout_eof = true;
                None
            }
        }
    }

    fn read_json_line(&mut self) -> serde_json::Value {
        self.read_json_line_timeout(DEFAULT_RESPONSE_TIMEOUT, "response line")
    }

    fn reply_body(&self, mut value: serde_json::Value) -> serde_json::Value {
        if !self.preserve_status_bar {
            strip_status_bar(&mut value);
        }
        value
    }

    fn read_json_line_timeout(&mut self, timeout: Duration, context: &str) -> serde_json::Value {
        assert!(
            !self.stdout_eof,
            "expected {context} but stdout was already at EOF from aft"
        );
        match self.stdout_rx.recv_timeout(timeout) {
            Ok(StdoutEvent::Json(value)) => self.reply_body(value),
            Ok(StdoutEvent::Eof) => {
                self.stdout_eof = true;
                // Stdout can close before the exit status and final stderr arrive.
                // Keep the wait bounded because EOF does not prove the child exited.
                let deadline = Instant::now() + Duration::from_secs(1);
                let child_status = loop {
                    let status = self.child.try_wait();
                    let stderr_drained = self
                        .stderr_capture_thread
                        .as_ref()
                        .is_none_or(|thread| thread.is_finished());
                    match status {
                        Ok(Some(status)) if stderr_drained || Instant::now() >= deadline => {
                            break format!("exited with status {status}");
                        }
                        Ok(None) if Instant::now() >= deadline => break "still running".into(),
                        Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                        Err(error) => break format!("try_wait error: {error}"),
                    }
                };
                let stderr_tail = self.read_stderr_tail();
                panic!(
                    "expected {context} but got EOF from aft (child {child_status})\n\
                     ↳ stderr tail (last {STDERR_TAIL_LINES} lines):\n{stderr_tail}"
                );
            }
            Ok(StdoutEvent::IoError(error)) => panic!("read from stdout: {error}"),
            Ok(StdoutEvent::ParseError { line, error }) => {
                panic!("parse response JSON: {error}; line: {line}")
            }
            Err(RecvTimeoutError::Timeout) => {
                let pid = self.child.id();
                let mut stacks = "not collected: child is not known to be running".to_string();
                let child_status = match self.child.try_wait() {
                    Ok(Some(status)) => format!("exited with status {status}"),
                    Ok(None) => {
                        // Sample before unwinding drops the handle and tears down
                        // the child. The sampler has its own independent deadline.
                        stacks = timeout_forensics::capture_stacks(pid);
                        "still running".to_string()
                    }
                    Err(error) => format!("try_wait error: {error}"),
                };
                let stderr_tail = self.read_stderr_tail();
                let request = self.last_request.as_deref().unwrap_or("<none sent>");
                panic!(
                    "timed out after {}s waiting for {context} from aft stdout (child {child_status})\n\
                     ↳ child pid: {pid}\n\
                     ↳ last sent request (pending response or push frame): {request}\n\
                     ↳ stderr tail (last {STDERR_TAIL_LINES} lines):\n{stderr_tail}\n\
                     ↳ stack capture:\n{stacks}",
                    timeout.as_secs()
                );
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.stdout_eof = true;
                panic!("expected {context} but stdout reader disconnected");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn queue_pending_frame_for_test(&mut self, frame: serde_json::Value) {
        self.pending_frames.push_back(frame);
    }

    /// Snapshot queues without acknowledging completions or polling task status.
    /// Save already-received frames before querying the daemon: servicing the
    /// diagnostic request can itself advance deferred configure replay.
    pub(crate) fn background_failure_context(&mut self, session: &str) -> serde_json::Value {
        let pending = self
            .pending_frames
            .iter()
            .filter(|frame| frame["session_id"].as_str().is_none_or(|id| id == session))
            .collect::<Vec<_>>();
        let queued = diagnostic_frames(&pending);
        let id = "background-failure-forensics";
        let request = serde_json::json!({
            "id": id, "session_id": session, "command": "bash_drain_completions"
        });
        let write = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| "stdin closed".to_string())
            .and_then(|stdin| {
                writeln!(stdin, "{request}")
                    .and_then(|_| stdin.flush())
                    .map_err(|error| error.to_string())
            });
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut registry = serde_json::json!({"error": "diagnostic drain timed out"});
        if let Err(error) = write {
            registry = serde_json::json!({"error": diagnostic_text(&error, 128)});
        } else {
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                match self.stdout_rx.recv_timeout(remaining) {
                    Ok(StdoutEvent::Json(frame)) if frame["id"] == id => {
                        registry = serde_json::json!({
                            "success": frame["success"],
                            "bg_completions": diagnostic_frames(&frame["bg_completions"].as_array()
                                .map(|items| items.iter().collect::<Vec<_>>()).unwrap_or_default()),
                            "pending_matches": diagnostic_frames(&frame["pending_matches"].as_array()
                                .map(|items| items.iter().collect::<Vec<_>>()).unwrap_or_default()),
                        });
                        break;
                    }
                    Ok(StdoutEvent::Json(frame)) => self.pending_frames.push_back(frame),
                    Ok(StdoutEvent::Eof) => {
                        self.stdout_eof = true;
                        registry = serde_json::json!({"error": "stdout EOF"});
                        break;
                    }
                    Ok(_) | Err(_) => break,
                }
            }
        }
        let stderr = self.read_stderr_tail();
        let mut start = stderr.len().saturating_sub(1024);
        while !stderr.is_char_boundary(start) {
            start += 1;
        }
        serde_json::json!({
            "pending_frames_before_probe": queued,
            "registry_pending_after_probe": registry,
            "child_pid": self.child.id(),
            "child_elapsed_ms": self.spawned_at.elapsed().as_millis(),
            "stderr_tail": &stderr[start..],
        })
    }

    /// Test-only entry point that drives `wait_for_child_exit` with a caller-
    /// supplied short timeout. Used by the exit-timeout forensics unit test to
    /// provoke the panic on a deliberately-still-alive child without widening
    /// any production timeout.
    #[cfg(test)]
    pub(crate) fn wait_for_child_exit_with_timeout(
        &mut self,
        timeout: Duration,
        context: &str,
    ) -> std::process::ExitStatus {
        self.wait_for_child_exit(timeout, context)
    }

    /// Send a configure command with project_root.
    pub fn configure(&mut self, project_root: &std::path::Path) -> serde_json::Value {
        // Build via serde_json so Windows paths (with backslashes) are
        // escaped correctly in the wire format. Hand-formatted JSON would
        // turn `C:\Users\...` into invalid escape sequences.
        let request = serde_json::json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": project_root.to_string_lossy(),
        });
        self.send(&request.to_string())
    }

    /// Send a configure command with `format_on_edit: true`.
    ///
    /// The default is now `false` (formatting after an edit can reflow the file
    /// under the agent), so tests that exercise the formatting subsystem
    /// (applied formatting, skip-reason taxonomy, missing-formatter warnings)
    /// must opt in explicitly. The OFF path is covered by its own tests.
    pub fn configure_format_on_edit(
        &mut self,
        project_root: &std::path::Path,
    ) -> serde_json::Value {
        let request = serde_json::json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": project_root.to_string_lossy(),
            "config": user_config(serde_json::json!({ "format_on_edit": true })),
        });
        self.send(&request.to_string())
    }

    /// Wait for and consume a `configure_warnings` push frame, returning its
    /// `warnings` array merged into the original configure response.
    ///
    /// Configure now defers the file-walk + missing-binary detection to a
    /// background thread (so it can return in <100 ms even on huge directories).
    /// Tests that previously relied on synchronous warnings should call this
    /// helper after `configure` to merge the async results back in:
    ///
    /// ```rust,ignore
    /// let configure = aft.send(json!({"id":"cfg",...}).to_string().as_str());
    /// let configure = aft.merge_configure_warnings(configure);
    /// // configure["warnings"] now contains the async warnings
    /// ```
    pub fn merge_configure_warnings(
        &mut self,
        mut configure: serde_json::Value,
    ) -> serde_json::Value {
        let frame = self.wait_for_configure_warnings_frame();
        let warnings = frame
            .get("warnings")
            .and_then(|warnings| warnings.as_array())
            .cloned()
            .unwrap_or_default();
        configure["warnings"] = serde_json::Value::Array(warnings);
        configure["warnings_pending"] = serde_json::Value::Bool(false);
        configure
    }

    /// Read frames until a `configure_warnings` push frame arrives, then
    /// return it. Panics if a non-frame response (one with an `id`) arrives
    /// before the frame, or if EOF is hit, or if no frame arrives within 60s.
    pub(crate) fn wait_for_configure_warnings_frame(&mut self) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        let poll_interval = Duration::from_millis(100);
        loop {
            while let Some(value) = self.pending_frames.pop_front() {
                if value.get("type").and_then(|kind| kind.as_str()) == Some("configure_warnings") {
                    return value;
                }
                // Other push frames (progress, bash_completed) are skipped silently.
            }

            let now = Instant::now();
            if now >= deadline {
                if self.diag_enabled {
                    self.panic_configure_warnings_timeout();
                } else {
                    panic!(
                        "timed out waiting for configure_warnings push frame after 60s — \
                         background configure-warnings worker either crashed or progress_sender \
                         was not installed"
                    );
                }
            }
            let remaining = deadline - now;
            let timeout = std::cmp::min(remaining, poll_interval);
            if let Some(value) = self.try_read_next_timeout(timeout) {
                if value.get("type").and_then(|kind| kind.as_str()) == Some("configure_warnings") {
                    return value;
                }
                // Other push frames (progress, bash_completed) are skipped silently.
                continue;
            }
            // No data within poll_interval — loop and re-check deadline.
        }
    }

    /// Send a raw line that should produce no response (e.g. empty line).
    /// Verifies the process is still alive by sending a follow-up ping.
    pub fn send_silent(&mut self, request: &str) {
        let request = self.prepare_request(request);
        self.last_request = Some(request.clone());
        let stdin = self.child.stdin.as_mut().expect("stdin handle");
        writeln!(stdin, "{}", request).expect("write to stdin");
        stdin.flush().expect("flush stdin");
    }

    /// Send bytes as one protocol line, including deliberately invalid UTF-8.
    pub fn send_bytes(&mut self, request: &[u8]) -> serde_json::Value {
        self.last_request = Some(String::from_utf8_lossy(request).into_owned());
        let stdin = self.child.stdin.as_mut().expect("stdin handle");
        stdin.write_all(request).expect("write protocol bytes");
        stdin.write_all(b"\n").expect("write protocol delimiter");
        stdin.flush().expect("flush stdin");
        self.read_json_line()
    }

    /// Stream a single line without materializing a large test payload in memory.
    pub fn send_streamed_line(
        &mut self,
        prefix: &[u8],
        mut payload: impl std::io::Read,
        suffix: &[u8],
    ) -> serde_json::Value {
        let stdin = self.child.stdin.as_mut().expect("stdin handle");
        stdin.write_all(prefix).expect("write prefix");
        std::io::copy(&mut payload, stdin).expect("stream payload");
        stdin.write_all(suffix).expect("write suffix");
        stdin.write_all(b"\n").expect("write delimiter");
        stdin.flush().expect("flush stdin");
        self.read_json_line()
    }

    /// Send a raw line and collect response lines until `predicate` returns true.
    pub fn send_until<F>(&mut self, request: &str, mut predicate: F) -> Vec<serde_json::Value>
    where
        F: FnMut(&serde_json::Value) -> bool,
    {
        let request = self.prepare_request(request);
        self.last_request = Some(request.clone());
        let stdin = self.child.stdin.as_mut().expect("stdin handle");
        writeln!(stdin, "{}", request).expect("write to stdin");
        stdin.flush().expect("flush stdin");

        let mut responses = Vec::new();
        loop {
            let value = self.read_next();
            let done = predicate(&value);
            responses.push(value);
            if done {
                return responses;
            }
        }
    }

    /// Close stdin and wait for the process to exit. Returns the exit status.
    pub fn shutdown(mut self) -> std::process::ExitStatus {
        drop(self.child.stdin.take());
        let status = self.wait_for_child_exit(SHUTDOWN_TIMEOUT, "shutdown after stdin close");
        self.finish_output_capture();
        status
    }

    /// Return the PID of the spawned aft process.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Path to the stderr capture log when `AFT_TEST_DIAG=1` is enabled.
    pub fn stderr_log_path(&self) -> Option<&Path> {
        self.stderr_log_path.as_deref()
    }

    /// Path to the stdout trace log when `AFT_TEST_DIAG=1` is enabled.
    pub fn stdout_trace_log_path(&self) -> Option<&Path> {
        self.stdout_trace_log_path.as_deref()
    }

    /// Read stderr contents after process exits.
    pub fn stderr_output(mut self) -> (std::process::ExitStatus, String) {
        drop(self.child.stdin.take());
        let status = self.wait_for_child_exit(SHUTDOWN_TIMEOUT, "stderr_output after stdin close");
        (status, self.finish_output_capture())
    }

    fn finish_output_capture(&mut self) -> String {
        // Waiting for AFT to exit does not guarantee EOF: a descendant can
        // still hold a writer. Bound both readers together before joining.
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        loop {
            let stdout_done = self
                .stdout_capture_thread
                .as_ref()
                .is_none_or(|t| t.is_finished());
            let stderr_done = self
                .stderr_capture_thread
                .as_ref()
                .is_none_or(|t| t.is_finished());
            if stdout_done && stderr_done {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "AFT process {} exited, but {} capture did not finish in {}s; a descendant may still hold the pipe\n{}",
                self.child.id(),
                match (stdout_done, stderr_done) {
                    (false, false) => "stdout and stderr",
                    (false, true) => "stdout",
                    _ => "stderr",
                },
                SHUTDOWN_TIMEOUT.as_secs(),
                self.read_stderr_tail(),
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(handle) = self.stdout_capture_thread.take() {
            let _ = handle.join();
        }
        self.stderr_capture_thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }

    fn wait_for_child_exit(
        &mut self,
        timeout: Duration,
        context: &str,
    ) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(None) => {
                    // Flake-queue forensics: before killing the child, snapshot
                    // what it was doing. A Windows-CI-only timeout failure in
                    // `configure_test::configure_does_not_warn_for_file_discovered_non_auto_installable_lsp`
                    // has been sighted multiple times as a bare timeout panic
                    // at this site with zero evidence about the child's state,
                    // and reruns pass — so the next sighting must explain
                    // itself. We capture the stderr tail, pid, and how long we
                    // waited; on Windows we also record the kill result so a
                    // PID-recycle reads differently from a genuine hang. The
                    // control flow is unchanged — this is still a panic — only
                    // the message is richer. No timeout widening (that is the
                    // masking move this repo forbids).
                    let pid = self.child.id();
                    let stderr_tail = self.read_stderr_tail();
                    let waited_secs = timeout.as_secs();
                    // On Windows, record the kill result so a PID-recycle
                    // (process gone between try_wait and kill) reads
                    // differently from a genuine hang. Unix kill results are
                    // not inspected — the stderr tail is the forensics there.
                    #[cfg(windows)]
                    let kill_note = match self.kill_child_for_timeout() {
                        Ok(()) => "kill returned Ok (process was still alive at kill time)".to_string(),
                        Err(error) => format!("kill returned Err: {error} (process may have exited between try_wait and kill — PID recycling?)"),
                    };
                    #[cfg(not(windows))]
                    let kill_note = {
                        let _ = self.kill_child_for_timeout();
                        "kill issued (Unix kill result not inspected; see stderr tail for child state)".to_string()
                    };
                    panic!(
                        "timed out after {waited_secs}s waiting for aft process exit during {context}\n\
                         ↳ child pid: {pid}\n\
                         ↳ {kill_note}\n\
                         ↳ stderr tail (last {STDERR_TAIL_LINES} lines):\n{stderr_tail}"
                    );
                }
                Err(error) => panic!("wait for process exit during {context}: {error}"),
            }
        }
    }

    /// Kill the child and wait for it to be reaped. Returns the kill result
    /// (used by the Windows exit-timeout panic to distinguish a genuine hang
    /// from a PID that was already gone — i.e. PID recycling).
    fn kill_child_for_timeout(&mut self) -> std::io::Result<()> {
        self.child.kill()?;
        let _ = self.child.wait();
        Ok(())
    }

    /// Return the last `STDERR_TAIL_LINES` lines of the child's stderr as a
    /// single string, joined by newlines. Reads from the in-memory ring buffer
    /// fed by the always-on drain thread, so it works even after the child has
    /// been killed and without touching a log file.
    fn read_stderr_tail(&self) -> String {
        let guard = self.stderr_tail.lock();
        match guard {
            Ok(tail) => tail.iter().cloned().collect::<Vec<_>>().join("\n"),
            Err(_) => "<stderr tail mutex poisoned>".to_string(),
        }
    }

    fn trace_event(&mut self, event: &str) {
        if !self.diag_enabled {
            return;
        }
        write_trace_event(&self.stdout_trace_log, self.spawned_at, event);
    }

    fn panic_configure_warnings_timeout(&mut self) -> ! {
        let stderr_log_path = self
            .stderr_log_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<disabled>".to_string());
        let stdout_trace_log_path = self
            .stdout_trace_log_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<disabled>".to_string());

        let child_status = match self.child.try_wait() {
            Ok(Some(status)) => format!("exited with status {status}"),
            Ok(None) => "still running".to_string(),
            Err(error) => format!("try_wait error: {error}"),
        };

        let pending_frames = describe_pending_frames(&self.pending_frames);
        let grace_read_result = self.grace_read_result(Duration::from_secs(5));

        let stderr_capture = read_log_file_tail(self.stderr_log_path.as_deref(), 64 * 1024);
        let stdout_trace = read_log_file_tail(self.stdout_trace_log_path.as_deref(), 64 * 1024);

        eprintln!("===== aft child stderr capture ({stderr_log_path}) =====\n{stderr_capture}");
        eprintln!("===== aft stdout trace ({stdout_trace_log_path}) =====\n{stdout_trace}");

        panic!(
            "timed out waiting for configure_warnings push frame after 60s\n \
             ↳ child status: {child_status}\n \
             ↳ pending_frames queue ({} entries):\n{}\n \
             ↳ stdout trace log: {stdout_trace_log_path}\n \
             ↳ stderr capture log: {stderr_log_path}\n \
             ↳ grace 5s read result: {grace_read_result}\n \
             ↳ full stderr capture:\n{stderr_capture}\n \
             ↳ full stdout trace:\n{stdout_trace}",
            self.pending_frames.len(),
            pending_frames
        );
    }

    fn grace_read_result(&mut self, timeout: Duration) -> String {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.try_read_next_timeout(timeout)
        })) {
            Ok(Some(value)) => format!("frame arrived: {}", value),
            Ok(None) => "timeout".to_string(),
            Err(_) => "io error: try_read_next_timeout panicked; see stdout trace".to_string(),
        }
    }
}

/// Tool-body assertions must not depend on when background TODO counts arrive.
/// Status-bar tests opt in to the unmodified wire reply instead.
fn strip_status_bar(response: &mut serde_json::Value) {
    let Some(serde_json::Value::String(text)) = response.get_mut("text") else {
        return;
    };
    let Some((body, bar)) = text.rsplit_once("\n\n[AFT E") else {
        return;
    };
    let count = |value: &str| {
        value == "?" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
    };
    let Some((errors, rest)) = bar.split_once(" W") else {
        return;
    };
    let Some((warnings, todos)) = rest.split_once(" | T") else {
        return;
    };
    if count(errors) && count(warnings) && todos.strip_suffix(']').is_some_and(count) {
        text.truncate(body.len());
    }
}

#[test]
fn strip_status_bar_only_removes_a_complete_status_tail() {
    for bar in ["[AFT E? W? | T0]", "[AFT E12 W3 | T456]"] {
        let mut response =
            serde_json::json!({"text": format!("tool body\n\n{bar}"), "complete": true});
        strip_status_bar(&mut response);
        assert_eq!(
            response,
            serde_json::json!({"text": "tool body", "complete": true})
        );
    }
    for text in [
        "tool body",
        "tool body\n\n[AFT E? W? | T1]\nmore body",
        "tool body\n\n[AFT Example]",
        "tool body\n\n[AFT E W? | T1]",
    ] {
        let mut response = serde_json::json!({"text": text});
        strip_status_bar(&mut response);
        assert_eq!(response["text"], text);
    }
}

fn diagnostic_text(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn diagnostic_frames(frames: &[&serde_json::Value]) -> serde_json::Value {
    let entries = frames
        .iter()
        .take(4)
        .map(|frame| {
            let mut summary = serde_json::Map::new();
            for key in ["type", "task_id", "session_id", "status"] {
                if let Some(value) = frame[key].as_str() {
                    summary.insert(key.into(), diagnostic_text(value, 64).into());
                }
            }
            serde_json::Value::Object(summary)
        })
        .collect::<Vec<_>>();
    serde_json::json!({"count": frames.len(), "first": entries})
}

pub(crate) fn assert_child_storage_isolated(command: &Command) {
    let explicit = |name: &str| {
        command
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(name))
            .and_then(|(_, v)| v)
    };
    let root = explicit("AFT_STORAGE_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| explicit("AFT_CACHE_DIR").filter(|v| !v.is_empty()))
        .or_else(|| explicit("XDG_DATA_HOME").filter(|v| !v.is_empty()))
        .or_else(|| explicit("HOME").filter(|v| !v.is_empty()))
        .expect("test child must have explicit isolated storage or host directories");
    // The folder itself may not exist yet. Resolve the nearest one that does,
    // so that a short Windows name for the temp folder is still recognized.
    let named = Path::new(root);
    let path = named
        .ancestors()
        .find_map(|existing| {
            let rest = named.strip_prefix(existing).ok()?;
            Some(existing.canonicalize().ok()?.join(rest))
        })
        .unwrap_or_else(|| named.to_path_buf());
    let temporary = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    let target = test_target_tmpdir();
    let target = target.canonicalize().unwrap_or(target);
    assert!(
        path.starts_with(&temporary)
            || path.starts_with(&target)
            || path.starts_with("/tmp")
            || path.starts_with("/private/tmp"),
        "test child cannot resolve storage to a real/default root: {}",
        path.display()
    );
}

#[test]
#[should_panic(expected = "test child cannot resolve storage to a real/default root")]
fn child_storage_guard_rejects_non_temporary_roots() {
    let mut command = Command::new("unused");
    command.env("AFT_STORAGE_DIR", "/not-a-temporary-root/cortexkit/aft");
    assert_child_storage_isolated(&command);
}

fn spawn_stdout_capture_thread(
    stdout: std::process::ChildStdout,
    trace_log: Option<Arc<Mutex<std::fs::File>>>,
    spawned_at: Instant,
) -> (Receiver<StdoutEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    write_trace_event(&trace_log, spawned_at, "STDOUT_EOF");
                    let _ = tx.send(StdoutEvent::Eof);
                    break;
                }
                Ok(_) => {
                    write_trace_event(
                        &trace_log,
                        spawned_at,
                        &format!("STDOUT_LINE: {}", truncate_for_trace(&line)),
                    );
                    match serde_json::from_str(line.trim()) {
                        Ok(value) => {
                            if tx.send(StdoutEvent::Json(value)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let rendered_line = truncate_for_trace(&line);
                            let _ = tx.send(StdoutEvent::ParseError {
                                line: rendered_line,
                                error: error.to_string(),
                            });
                            break;
                        }
                    }
                }
                Err(error) => {
                    write_trace_event(
                        &trace_log,
                        spawned_at,
                        &format!("STDOUT_READ_ERR: {:?}: {}", error.kind(), error),
                    );
                    let _ = tx.send(StdoutEvent::IoError(format!(
                        "{:?}: {}",
                        error.kind(),
                        error
                    )));
                    break;
                }
            }
        }
    });

    (rx, handle)
}

fn write_trace_event(
    trace_log: &Option<Arc<Mutex<std::fs::File>>>,
    spawned_at: Instant,
    event: &str,
) {
    let Some(log) = trace_log else {
        return;
    };
    let elapsed_ms = spawned_at.elapsed().as_millis();
    let mut log = log.lock().expect("lock aft stdout trace log");
    writeln!(log, "[{}][{}] {}", iso_timestamp_now(), elapsed_ms, event)
        .expect("write aft stdout trace log");
    log.flush().expect("flush aft stdout trace log");
}

fn spawn_stderr_capture_thread(
    stderr: std::process::ChildStderr,
    stderr_log_path: PathBuf,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&stderr_log_path)
            .expect("open aft stderr capture log");
        let mut captured = Vec::new();
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    log.write_all(&buffer)
                        .expect("write aft stderr capture log");
                    log.flush().expect("flush aft stderr capture log");
                    captured.extend_from_slice(&buffer);
                    append_stderr_tail(&stderr_tail, &buffer);
                    eprint!("{}", String::from_utf8_lossy(&buffer));
                }
                Err(error) => {
                    let message = format!("[aft-test stderr capture read error: {error}]\n");
                    log.write_all(message.as_bytes())
                        .expect("write aft stderr capture error");
                    log.flush().expect("flush aft stderr capture error");
                    captured.extend_from_slice(message.as_bytes());
                    append_stderr_tail(&stderr_tail, message.as_bytes());
                    eprint!("{message}");
                    break;
                }
            }
        }
        String::from_utf8_lossy(&captured).into_owned()
    })
}

/// Drain stderr into the in-memory tail ring buffer only — no log file, no
/// `eprint!`. This is the non-DIAG path: stderr stays suppressed (so ~600
/// integration spawns don't interleave noise), but the rolling tail is still
/// available for the exit-timeout panic message. Returns the full captured
/// stderr on join so `stderr_output()` keeps working.
fn spawn_stderr_tail_only_thread(
    stderr: std::process::ChildStderr,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut captured = Vec::new();
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    append_stderr_tail(&stderr_tail, &buffer);
                    captured.extend_from_slice(&buffer);
                }
                Err(error) => {
                    let message = format!("[aft-test stderr capture read error: {error}]\n");
                    append_stderr_tail(&stderr_tail, message.as_bytes());
                    captured.extend_from_slice(message.as_bytes());
                    break;
                }
            }
        }
        String::from_utf8_lossy(&captured).into_owned()
    })
}

/// Append a raw stderr byte chunk (one read_until line) to the rolling tail
/// ring buffer, trimming a trailing newline. Mirrors the LSP client's
/// `append_stderr_tail` (crates/aft/src/lsp/client.rs) so the two read
/// identically.
fn append_stderr_tail(tail: &Arc<Mutex<VecDeque<String>>>, bytes: &[u8]) {
    let Ok(mut guard) = tail.lock() else {
        return;
    };
    let line = String::from_utf8_lossy(bytes);
    let line = line.trim_end_matches(['\r', '\n']);
    if guard.len() == STDERR_TAIL_LINES {
        guard.pop_front();
    }
    guard.push_back(line.to_string());
}

fn truncate_for_trace(line: &str) -> String {
    const LIMIT: usize = 4096;
    let bytes = line.as_bytes();
    let mut rendered = if bytes.len() <= LIMIT {
        line.to_string()
    } else {
        let mut end = LIMIT;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        format!(
            "{}...[truncated at 4096B, total {}bytes]",
            &line[..end],
            bytes.len()
        )
    };
    if rendered.ends_with('\n') {
        rendered.pop();
        if rendered.ends_with('\r') {
            rendered.pop();
        }
    }
    rendered
}

fn read_log_file_tail(path: Option<&Path>, max_bytes: usize) -> String {
    const MAX: usize = 64 * 1024;
    let max_bytes = max_bytes.min(MAX);
    match path {
        Some(path) => {
            let result = (|| -> std::io::Result<String> {
                let mut file = std::fs::File::open(path)?;
                let len = file.metadata()?.len() as usize;
                if len <= max_bytes {
                    let mut s = String::new();
                    use std::io::Read;
                    file.read_to_string(&mut s)?;
                    return Ok(s);
                }

                use std::io::{Read, Seek, SeekFrom};
                file.seek(SeekFrom::End(-(max_bytes as i64)))?;
                let mut buf = Vec::with_capacity(max_bytes);
                file.read_to_end(&mut buf)?;
                let lossy = String::from_utf8_lossy(&buf).into_owned();
                // Drop the (potentially mid-multibyte) first line so output starts clean.
                let after_first_newline = lossy.find('\n').map(|i| i + 1).unwrap_or(0);
                Ok(format!(
                    "...[truncated to tail {max_bytes}B of total {len}B]\n{}",
                    &lossy[after_first_newline..]
                ))
            })();
            result.unwrap_or_else(|error| format!("<failed to read {}: {error}>", path.display()))
        }
        None => "<disabled>".to_string(),
    }
}

fn describe_pending_frames(pending_frames: &VecDeque<serde_json::Value>) -> String {
    if pending_frames.is_empty() {
        return "    <empty>".to_string();
    }
    pending_frames
        .iter()
        .map(|frame| {
            let frame_type = frame
                .get("type")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let id = frame.get("id").cloned().unwrap_or(serde_json::Value::Null);
            let message = frame.get("message").cloned();
            match message {
                Some(message) => format!(
                    "    - {{ type: {}, id: {}, message: {} }}",
                    frame_type, id, message
                ),
                None => format!("    - {{ type: {}, id: {} }}", frame_type, id),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn iso_timestamp_now() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_seconds = duration.as_secs() as i64;
    let millis = duration.subsec_millis();
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

mod manifest_dir;
pub use manifest_dir::manifest_dir;

pub fn cargo_manifest_dir() -> PathBuf {
    manifest_dir().to_path_buf()
}

pub(crate) fn test_target_tmpdir() -> PathBuf {
    // Archive runs can move to another drive, and nextest remaps the manifest
    // directory but does not set CARGO_TARGET_TMPDIR. Keep logs in the test
    // checkout so they survive cleanup of nextest's temporary extraction.
    let folder = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            manifest_dir()
                .parent()
                .and_then(Path::parent)
                .expect("AFT package must be under the workspace's crates directory")
                .join("target/tmp")
        });
    // Only cargo creates it, and only for a build on this computer.
    std::fs::create_dir_all(&folder).expect("create the shared test folder");
    folder
}

/// Resolve a fixture file path relative to the project root.
pub fn fixture_path(name: &str) -> PathBuf {
    cargo_manifest_dir()
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Build a user-tier config entry for configure requests.
pub fn user_config_tier(doc: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "tier": "user",
        "source": "/tmp/aft-test-user-aft.jsonc",
        "doc": doc.to_string(),
    })
}

/// Build a one-entry `config` tier array for configure requests.
pub fn user_config(doc: serde_json::Value) -> serde_json::Value {
    serde_json::json!([user_config_tier(doc)])
}

// ---------------------------------------------------------------------------
// Shared warn-level log capture for integration tests
//
// All integration tests compile into ONE binary, and `log` allows exactly one
// global logger per process. Previously two test modules each installed their
// own logger via `log::set_boxed_logger(...).expect(...)`; whichever ran second
// panicked with `SetLoggerError`, and even without the panic only one module's
// logger could win — the other module's `take_logs()` would read an empty
// buffer because records routed to the winner's storage.
//
// A single process-global logger routes each record to the buffer for the test
// thread that emitted it. `init_test_logger()` captures warnings by default; a
// test that needs lower-severity records can request a wider thread-local level
// without widening another test's buffer.

use std::sync::Once as StdOnce;

thread_local! {
    static THREAD_LOGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    static THREAD_LOG_LEVEL: std::cell::Cell<log::LevelFilter> =
        const { std::cell::Cell::new(log::LevelFilter::Warn) };
}

static SHARED_LOGGER_INIT: StdOnce = StdOnce::new();

struct ThreadLocalTestLogger;

impl log::Log for ThreadLocalTestLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        THREAD_LOG_LEVEL.with(|level| metadata.level().to_level_filter() <= level.get())
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let line = format!("{}", record.args());
            THREAD_LOGS.with(|logs| logs.borrow_mut().push(line));
        }
    }

    fn flush(&self) {}
}

/// The product writes some lines through `log` and others as `tracing` events.
/// Both reach the same buffer, so a test for a missing line can't pass only
/// because it listened to the other one.
struct ThreadLocalTestEvents;

impl tracing::Subscriber for ThreadLocalTestEvents {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event()
    }

    fn register_callsite(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        // The level is a thread's own choice, so it is checked per event.
        if metadata.is_event() {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line {
            message: String,
            fields: String,
        }
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                if field.name() == "message" {
                    let _ = write!(self.message, "{value:?}");
                } else {
                    let _ = write!(self.fields, " {}={value:?}", field.name());
                }
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.record_debug(field, &format_args!("{value}"));
            }
        }

        let level = match *event.metadata().level() {
            tracing::Level::ERROR => log::LevelFilter::Error,
            tracing::Level::WARN => log::LevelFilter::Warn,
            tracing::Level::INFO => log::LevelFilter::Info,
            tracing::Level::DEBUG => log::LevelFilter::Debug,
            tracing::Level::TRACE => log::LevelFilter::Trace,
        };
        if THREAD_LOG_LEVEL.with(|captured| level > captured.get()) {
            return;
        }
        let mut line = Line {
            message: String::new(),
            fields: String::new(),
        };
        event.record(&mut line);
        THREAD_LOGS.with(|logs| logs.borrow_mut().push(line.message + &line.fields));
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Install the shared thread-local-capturing logger (once per process) and
/// clear the CURRENT thread's captured logs so each test starts clean.
pub fn init_test_logger() {
    init_test_logger_with_level(log::LevelFilter::Warn);
}

/// Capture through `level` on this thread without widening another test's
/// thread-local log buffer.
pub fn init_test_logger_with_level(level: log::LevelFilter) {
    SHARED_LOGGER_INIT.call_once(|| {
        // Another test harness may already have installed the process-global
        // logger. Keep using it if that happened. Debug is the global ceiling so
        // a thread can request lower-severity capture without widening another buffer.
        let _ = log::set_boxed_logger(Box::new(ThreadLocalTestLogger));
        let _ = tracing::subscriber::set_global_default(ThreadLocalTestEvents);
        log::set_max_level(log::LevelFilter::Debug);
    });
    THREAD_LOG_LEVEL.with(|thread_level| thread_level.set(level));
    THREAD_LOGS.with(|logs| logs.borrow_mut().clear());
}

/// Drain the logs captured on the current thread since the last initialization,
/// then restore the default warning-level filter.
pub fn take_logs() -> Vec<String> {
    THREAD_LOG_LEVEL.with(|level| level.set(log::LevelFilter::Warn));
    THREAD_LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut()))
}

#[cfg(test)]
mod exit_timeout_forensics_tests {
    use super::*;

    #[test]
    fn background_failure_context_bounds_payloads_and_preserves_pending_frames() {
        let mut aft = AftProcess::spawn();
        // Finish the stderr reader before injecting a synthetic tail, so real
        // startup logging cannot race the payload-boundary assertions below.
        drop(aft.child.stdin.take());
        assert!(aft
            .wait_for_child_exit(SHUTDOWN_TIMEOUT, "forensics fixture shutdown")
            .success());
        aft.stderr_capture_thread.take().unwrap().join().unwrap();
        let frame = serde_json::json!({
            "type": "bash_completed", "session_id": "forensics-session", "task_id": "other",
            "output_preview": "sensitive preview must not be printed".repeat(1024),
        });
        for _ in 0..20 {
            aft.queue_pending_frame_for_test(frame.clone());
        }
        aft.stderr_tail
            .lock()
            .unwrap()
            .push_back(format!("{}tail-sentinel", "é".repeat(8192)));
        let context = aft.background_failure_context("forensics-session");
        assert_eq!(context["pending_frames_before_probe"]["count"], 20);
        assert_eq!(
            context["pending_frames_before_probe"]["first"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert!(context["stderr_tail"]
            .as_str()
            .unwrap()
            .ends_with("tail-sentinel"));
        assert!(context.to_string().len() < 4096);
        assert!(!context.to_string().contains("sensitive preview"));
        for _ in 0..20 {
            assert_eq!(
                aft.try_read_next_timeout(Duration::ZERO),
                Some(frame.clone())
            );
        }
        assert!(aft.shutdown().success());
    }

    #[test]
    fn response_eof_reports_exit_status_and_stderr_tail() {
        let mut aft = AftProcess::spawn();
        let pong = aft.send(r#"{"id":"forensics-ping","command":"ping"}"#);
        assert_eq!(pong["success"], true);
        drop(aft.child.stdin.take());
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
            aft.read_json_line_timeout(DEFAULT_RESPONSE_TIMEOUT, "response line");
        }));
        let message = panic_message_string(&panic.expect_err("missing response must panic"));
        let status = aft.child.try_wait().unwrap().expect("child has exited");
        assert!(status.success(), "{status}");
        assert!(
            message.contains("expected response line but got EOF"),
            "{message}"
        );
        assert!(
            message.contains(&format!("exited with status {status}")),
            "{message}"
        );
        assert!(message.contains("stdin closed, shutting down"), "{message}");
    }

    #[test]
    fn response_timeout_captures_live_child_stacks_request_and_stderr() {
        let mut aft = AftProcess::spawn();
        let pong = aft.send(r#"{"id":"forensics-ping","command":"ping"}"#);
        assert_eq!(pong["success"], true);
        // Keep the response channel idle without stopping the child, so this
        // exercises the live-child timeout path deterministically.
        let (_sender, receiver) = mpsc::channel();
        aft.stdout_rx = receiver;
        let request = r#"{"id":"pending-forensics-request","command":"ping"}"#;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            aft.send_with_timeout(request, Duration::from_millis(50))
        }));
        let message = panic_message_string(&result.expect_err("response must time out"));
        assert!(
            message.contains(request),
            "missing pending request: {message}"
        );
        assert!(message.contains("child pid"), "missing pid: {message}");
        assert!(message.contains("stderr tail"), "missing stderr: {message}");
        assert!(
            message.contains("INFO  aft: standalone bridge started"),
            "missing child stderr: {message}"
        );
        assert!(
            message.contains("stack capture"),
            "missing stacks: {message}"
        );
        #[cfg(target_os = "macos")]
        assert!(
            message.contains("sample"),
            "missing sampler name: {message}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            message.contains("/proc/"),
            "missing sampler name: {message}"
        );
        assert!(aft.child.try_wait().unwrap().is_none());
        aft.shutdown();
    }

    /// A deliberately-still-alive `aft` child must produce an exit-timeout
    /// panic whose message carries evidence: the stderr tail (so the next
    /// Windows-CI sighting of the
    /// `configure_test::configure_does_not_warn_for_file_discovered_non_auto_installable_lsp`
    /// timeout flake explains what the child was doing) and the request
    /// context string.
    ///
    /// We spawn `aft`, drive a ping round-trip so the child has emitted its
    /// `INFO  aft: standalone bridge started` stderr banner, then call `wait_for_child_exit` with
    /// a 50 ms timeout. The child is still waiting on stdin, so the deadline
    /// elapses and the panic fires. `catch_unwind` lets us inspect the message
    /// without failing the test.
    #[test]
    fn exit_timeout_panic_carries_stderr_tail_and_context() {
        let mut aft = AftProcess::spawn();
        // Drive the child through a request so it has fully initialized its
        // logger and emitted the `INFO  aft: standalone bridge started` banner to stderr. A ping
        // round-trip proves the dispatch loop is live and the stderr drain
        // thread has had time to read the startup line into the tail buffer.
        let pong = aft.send(r#"{"id":"forensics-ping","command":"ping"}"#);
        assert_eq!(
            pong["success"], true,
            "ping should succeed before forensics probe: {pong:?}"
        );
        // Give the stderr drain thread a beat to land the startup line.
        std::thread::sleep(Duration::from_millis(50));

        let context = "deliberately-hung-child forensics probe";
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            aft.wait_for_child_exit_with_timeout(Duration::from_millis(50), context)
        }));

        let payload =
            result.expect_err("wait_for_child_exit should have panicked on the still-alive child");
        let message = panic_message_string(&payload);

        assert!(
            message.contains(context),
            "panic message should contain the context string; got: {message}"
        );
        assert!(
            message.contains("stderr tail"),
            "panic message should label the stderr tail section; got: {message}"
        );
        assert!(
            message.contains("INFO  aft: standalone bridge started"),
            "panic message should carry the child's stderr startup record; \
             got: {message}"
        );
        assert!(
            message.contains("child pid"),
            "panic message should report the child pid; got: {message}"
        );
    }

    /// Extract a String from a panic payload (the form `panic!` with a format
    /// string produces).
    fn panic_message_string(payload: &Box<dyn std::any::Any + Send>) -> String {
        if let Some(s) = payload.downcast_ref::<&str>() {
            return (*s).to_string();
        }
        if let Some(s) = payload.downcast_ref::<String>() {
            return s.clone();
        }
        "<non-string panic payload>".to_string()
    }
}

/// Canonicalize a path the way the LSP subsystem reports it: canonical form
/// with the Windows verbatim (`\\?\`) prefix stripped. Test expectations that
/// compare against server-reported file paths must use this instead of bare
/// `fs::canonicalize`, whose verbatim output on Windows never matches the
/// normalized paths the product emits.
pub fn canonicalize_like_product(path: &std::path::Path) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(path).expect("canonicalize test path");
    let display = canonical.display().to_string();
    #[cfg(windows)]
    {
        if let Some(stripped) = display.strip_prefix(r"\\?\UNC\") {
            return std::path::PathBuf::from(format!(r"\\{stripped}"));
        }
        if let Some(stripped) = display.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(stripped);
        }
    }
    std::path::PathBuf::from(display)
}

pub(crate) mod aft_binary;
/// Cold locked starts now return pending. Fixtures that need a ready server
/// wait through the same public completion path as an owned manager.
pub fn settled_lsp<R>(
    manager: &mut aft::lsp::manager::LspManager,
    operation: impl Fn(&mut aft::lsp::manager::LspManager) -> R,
) -> R {
    let initial = operation(manager);
    if !manager.has_pending_startups() {
        return initial;
    }
    assert!(
        manager.wait_for_startups(std::time::Instant::now() + std::time::Duration::from_secs(30))
    );
    operation(manager)
}

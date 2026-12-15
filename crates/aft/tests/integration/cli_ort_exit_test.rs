//! A one-shot CLI command must not end while a background thread is inside
//! ONNX Runtime. Ending runs ONNX Runtime's C++ static destructors, and a
//! meaning-search fill still creating its embedding session then reads freed
//! memory and the process dies with SIGSEGV after its output is complete.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::test_helpers::aft_binary;

const EVENT_WAIT: Duration = Duration::from_secs(30);

struct WarmupChild {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Drop for WarmupChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A throwaway HOME, storage folder and one-file project, plus the folder a
/// test hook uses for its `entered`, `release` and `left` files.
struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    storage: PathBuf,
    root: PathBuf,
    hold: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let storage = temp.path().join("storage");
        let root = temp.path().join("root");
        let hold = temp.path().join("hold");
        for dir in [&home, &storage, &root.join("src"), &hold] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn greet() -> &'static str {\n    \"hello\"\n}\n",
        )
        .unwrap();
        Self {
            _temp: temp,
            home,
            storage,
            root,
            hold,
        }
    }

    fn spawn_warmup(&self, args: &[&str], hooks: &[(&str, &Path)]) -> WarmupChild {
        let mut child = Command::new(aft_binary::aft_binary())
            .arg("warmup")
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .env_clear()
            // Keep the search path, and on Windows the system folder: AFT needs
            // git to decide whether the root is a repository, and on Windows it
            // cannot find git, or run it, without them. The meaning-search fill
            // then never starts and the test never reaches the exit it checks.
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs(std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value)))
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", &self.home)
            .env("LOCALAPPDATA", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.home)
            .env("XDG_DATA_HOME", &self.home)
            .env("XDG_STATE_HOME", &self.home)
            .env("AFT_STORAGE_DIR", &self.storage)
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .envs(hooks.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (lines_tx, lines_rx) = mpsc::channel();
        forward_lines(child.stdout.take().unwrap(), lines_tx.clone());
        forward_lines(child.stderr.take().unwrap(), lines_tx);
        WarmupChild {
            child,
            lines: lines_rx,
        }
    }
}

fn forward_lines(stream: impl Read + Send + 'static, lines: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let _ = lines.send(line);
        }
    });
}

fn wait_for_file(path: &Path, run: &mut WarmupChild, what: &str) {
    let deadline = Instant::now() + EVENT_WAIT;
    while !path.exists() {
        if let Some(status) = run.child.try_wait().unwrap() {
            // Give the reader a moment to pass on the last lines aft wrote.
            std::thread::sleep(Duration::from_millis(200));
            let output: Vec<String> = run.lines.try_iter().collect();
            panic!("aft exited with {status} before {what}; output: {output:#?}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Reads output lines until one starts with `prefix`; returns every line read.
fn wait_for_line(run: &WarmupChild, prefix: &str) -> Vec<String> {
    let deadline = Instant::now() + EVENT_WAIT;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match run.lines.recv_timeout(remaining) {
            Ok(line) => {
                let done = line.starts_with(prefix);
                seen.push(line);
                if done {
                    return seen;
                }
            }
            Err(error) => panic!("no line starting {prefix:?} ({error}); output so far: {seen:#?}"),
        }
    }
}

fn wait_for_exit(run: &mut WarmupChild) -> ExitStatus {
    let deadline = Instant::now() + EVENT_WAIT;
    loop {
        if let Some(status) = run.child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "warmup did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// After the command's last output line: the process must still be running
/// while the hold keeps its ONNX Runtime section open, and must end with
/// `expected_code` only after the section has been left.
fn assert_exit_waits_for_the_section(
    run: &mut WarmupChild,
    mut seen: Vec<String>,
    hold: &Path,
    expected_code: i32,
) {
    // Without the quiesce the process ends within milliseconds of its last
    // output line, while the section is still open.
    std::thread::sleep(Duration::from_secs(1));
    let early = run.child.try_wait().unwrap();
    if early.is_some() {
        seen.extend(run.lines.try_iter());
        panic!(
            "warmup exited ({early:?}) while a thread was inside an ONNX Runtime section; \
             output: {seen:#?}"
        );
    }
    assert!(
        !hold.join("left").exists(),
        "the hold left its section before it was released"
    );

    std::fs::write(hold.join("release"), b"").unwrap();
    let status = wait_for_exit(run);
    // The command's exit code is unchanged.
    assert_eq!(status.code(), Some(expected_code), "{status}");
    assert!(
        hold.join("left").exists(),
        "the process ended before the hold finished its ONNX Runtime section"
    );
}

#[test]
fn warmup_exit_waits_for_a_fill_inside_model_creation() {
    let fixture = Fixture::new();
    let expire = fixture.hold.join("expire");
    let mut run = fixture.spawn_warmup(
        &["--only", "semantic", "--timeout", "2000"],
        &[
            ("AFT_TEST_HOLD_FILL_MODEL_CREATION", &fixture.hold),
            ("AFT_TEST_WARMUP_TIMEOUT_FILE", &expire),
        ],
    );
    wait_for_file(
        &fixture.hold.join("entered"),
        &mut run,
        "the fill entered model creation",
    );
    // Expire the readiness deadline once the fill is inside the section, no
    // matter how long the checkout took to get the fill started.
    std::fs::write(expire, b"").unwrap();
    // The timeout message is printed on the way out, before the exit path.
    let seen = wait_for_line(&run, "aft warmup timed out");
    assert_exit_waits_for_the_section(&mut run, seen, &fixture.hold, 1);
}

#[test]
fn warmup_timeout_exits_before_a_fill_held_outside_model_creation() {
    let fixture = Fixture::new();
    let expire = fixture.hold.join("expire");
    std::fs::write(fixture.hold.join("block-entry"), b"").unwrap();
    let mut run = fixture.spawn_warmup(
        &["--only", "semantic", "--timeout", "2000"],
        &[
            ("AFT_TEST_HOLD_FILL_MODEL_CREATION", &fixture.hold),
            ("AFT_TEST_WARMUP_TIMEOUT_FILE", &expire),
        ],
    );
    wait_for_file(
        &fixture.hold.join("before-entry"),
        &mut run,
        "the fill reached the hold before model creation",
    );

    // A pending fill does not extend warmup's budget. If the deadline expires
    // before the ORT section opens, nothing needs to be released for exit.
    std::fs::write(expire, b"").unwrap();
    wait_for_line(
        &run,
        "aft warmup timed out after 2000ms; pending: semantic_index=",
    );
    let status = wait_for_exit(&mut run);
    assert_eq!(status.code(), Some(1), "{status}");
    assert!(!fixture.hold.join("entered").exists());
}

#[cfg(debug_assertions)]
#[test]
fn semantic_only_warmup_does_not_start_lsp_cache_validation() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.root.join("src/lib.rs")).unwrap();
    std::fs::write(fixture.root.join("app.ts"), "export const value = 1;\n").unwrap();
    let expire = fixture.hold.join("expire");
    let validating = fixture.hold.join("validating-lsp-cache");
    let release = fixture.hold.join("release-lsp-validation");
    std::fs::write(fixture.hold.join("block-entry"), b"").unwrap();
    let mut run = fixture.spawn_warmup(
        &["--only", "semantic", "--timeout", "2000"],
        &[
            ("AFT_TEST_HOLD_FILL_MODEL_CREATION", &fixture.hold),
            ("AFT_TEST_WARMUP_TIMEOUT_FILE", &expire),
            ("AFT_TEST_LSP_CACHE_VALIDATION_DELAY_MS", Path::new("30000")),
            ("AFT_TEST_LSP_CACHE_VALIDATION_SIGNAL", &validating),
            ("AFT_TEST_LSP_CACHE_VALIDATION_RELEASE", &release),
        ],
    );
    wait_for_file(
        &fixture.hold.join("before-entry"),
        &mut run,
        "the semantic fill reached model creation",
    );

    // Keep warmup live long enough for an incorrectly started coordinator to
    // reach validation. The validation hook signals before any npm or network work.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        assert!(!validating.exists(), "warmup started LSP cache validation");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&expire, b"").unwrap();
    assert_eq!(wait_for_exit(&mut run).code(), Some(1));
    assert!(!validating.exists(), "warmup started LSP cache validation");
}

#[test]
fn successful_warmup_returns_only_after_an_open_section_ends() {
    let fixture = Fixture::new();
    // The hook opens an ONNX Runtime section before the command runs and
    // holds it until `release` exists. Warming only the search index needs
    // no ONNX Runtime, so the command itself succeeds quickly and the process
    // ends through the success path (exit code 0).
    let mut run = fixture.spawn_warmup(
        &["--only", "search", "--timeout", "60000"],
        &[("AFT_TEST_HOLD_ORT_SECTION_AT_EXIT", &fixture.hold)],
    );
    wait_for_file(
        &fixture.hold.join("entered"),
        &mut run,
        "the hook opened its section",
    );
    let seen = wait_for_line(&run, "aft warmup: ready");
    assert_exit_waits_for_the_section(&mut run, seen, &fixture.hold, 0);
}

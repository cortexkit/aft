use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn pipe_entry_answers_ping_and_stops_at_eof() {
    const CHILD: &str = "AFT_PIPE_ENTRY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        crate::startup::register_runtime_hooks();
        super::run(crate::dispatch::dispatch);
        return;
    }

    let home = tempfile::tempdir().expect("isolated pipe child home");
    // Start the test executable, not the aft binary or its argument parser.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::pipe_entry_answers_ping_and_stops_at_eof")
                .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
                .unwrap(),
            "--quiet",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("APPDATA", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("AFT_CACHE_DIR", home.path())
        .env("AFT_STORAGE_DIR", home.path())
        .env_remove("AFT_TEST_STANDALONE_INITIAL_REQUEST_COUNT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start pipe test child");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (reply_tx, reply_rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            // The test harness prints its own status lines, not JSON frames.
            if line.starts_with(b"{") {
                let _ = reply_tx.send(line.clone());
            }
            line.clear();
        }
        Ok::<(), std::io::Error>(())
    });
    let reply = stdin
        .write_all(b"{\"id\":\"pipe-entry\",\"command\":\"ping\"}\n")
        .and_then(|()| {
            reply_rx
                .recv_timeout(Duration::from_secs(30))
                .map_err(std::io::Error::other)
        });
    let running_before_eof = child.try_wait().unwrap().is_none();
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll pipe child") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop hung pipe child");
            child.wait().expect("reap pipe child");
            panic!("pipe child did not exit after stdin closed");
        }
        thread::sleep(Duration::from_millis(10));
    };
    reader.join().unwrap().unwrap();
    assert!(running_before_eof, "pipe child exited before stdin closed");
    assert_eq!(
        reply.expect("ping reply while stdin is open"),
        b"{\"id\":\"pipe-entry\",\"success\":true,\"command\":\"pong\"}\n"
    );
    assert!(status.success(), "pipe child exited with {status}");
    assert!(reply_rx.try_recv().is_err(), "unexpected extra JSON frame");
}

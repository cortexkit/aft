use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;

#[cfg(target_os = "linux")]
#[path = "supervisor_linux_tests.rs"]
mod linux;

#[test]
#[ignore = "entry for a separately spawned test process"]
fn supervisor_test_entry() {
    std::process::exit(run_supervisor());
}

struct Fixture {
    root: tempfile::TempDir,
    executable: std::path::PathBuf,
}

impl Fixture {
    fn new(script: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("vercel");
        fs::write(&executable, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join("stdin"), "from pipe\n").unwrap();
        Self { root, executable }
    }

    fn stage(&self) -> (Staged, UnixStream) {
        self.stage_with_owners(None)
    }

    fn stage_with_owners(&self, gh_owners: Option<DoorOwners>) -> (Staged, UnixStream) {
        let (client, supervisor) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let call = Call {
            program: if gh_owners.is_some() { "gh" } else { "vercel" }.into(),
            arguments: vec!["deploy".into()],
            cwd: self.root.path().as_os_str().to_owned(),
            executable: ProgramIdentity::inspect(&self.executable).unwrap(),
            environment: [("PATH".into(), "/usr/bin:/bin".into())].into(),
            shown: "vercel deploy".into(),
            gh_owners,
            result: None,
        };
        let descriptors = Descriptors {
            stdin: File::open(self.root.path().join("stdin")).unwrap().into(),
            stdout: File::create(self.root.path().join("stdout"))
                .unwrap()
                .into(),
            stderr: File::create(self.root.path().join("stderr"))
                .unwrap()
                .into(),
            working_directory: File::open(self.root.path()).unwrap().into(),
        };
        let mut command = Command::new(std::env::current_exe().unwrap());
        let (_, module) = module_path!().split_once("::").unwrap();
        command.args([
            "--ignored",
            "--exact",
            &format!("{module}::supervisor_test_entry"),
        ]);
        let staged = PreparedStart {
            visibility: Visibility::OutsideSandbox,
            call,
            descriptors,
            omitted: vec![],
            result_storage: None,
        }
        .stage_stream(supervisor, command)
        .unwrap();
        (staged, client)
    }
}

#[test]
fn gh_owner_change_after_handoff_refuses_before_upstream_starts() {
    let fixture = Fixture::new(": > did-run");
    let _state = aft_base::test_env::gh_shim_state_guard();
    let root = std::path::PathBuf::from(std::env::var_os("AFT_GH_SHIM_STATE_DIR").unwrap());
    let owners = DoorOwners::capture().unwrap();
    let (mut staged, client) = fixture.stage_with_owners(Some(owners));
    fs::write(
        root.join("gh-live-owners.json"),
        r#"{"format_version":1,"generation":1,"repositories":{"example/project":"agent"}}"#,
    )
    .unwrap();
    staged.release(vec![]).unwrap();
    assert_eq!(
        super::super::read_reply(&client).unwrap(),
        Reply::Refused {
            reason: Stop::Line {
                line: DOOR_OWNERS_CHANGED.into()
            },
        }
    );
    assert!(!fixture.root.path().join("did-run").exists());
}

#[test]
fn detached_supervisor_keeps_the_streams_and_exit_code() {
    let fixture = Fixture::new("read -r line; : > did-run; printf '%s: %s\\n' \"$1\" \"$line\"; printf 'stderr\\n' >&2; exit 42");
    let (mut staged, client) = fixture.stage();
    assert!(!fixture.root.path().join("did-run").exists());
    staged.release(vec![]).unwrap();
    let (tx, rx) = mpsc::channel();
    staged.reap(
        || {},
        move |status| {
            tx.send(status.is_some_and(|status| status.success()))
                .unwrap()
        },
    );
    assert_eq!(
        super::super::read_reply(&client).unwrap(),
        Reply::Started {
            shown_call: Some("vercel deploy".into()),
            notices: vec![]
        }
    );
    assert_eq!(
        super::super::read_reply(&client).unwrap(),
        Reply::Ended {
            result: End::Exit { code: 42 }
        }
    );
    assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
    assert!(fixture.root.path().join("did-run").exists());
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("stdout")).unwrap(),
        "deploy: from pipe\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("stderr")).unwrap(),
        "stderr\n"
    );
}

#[test]
fn start_receipt_is_observed_before_the_supervisor_is_reaped() {
    let fixture = Fixture::new("exec /bin/sleep 30");
    let (mut staged, mut client) = fixture.stage();
    let receipt = std::sync::Arc::new(staged.receipt().unwrap());
    let reader = receipt.clone();
    let (started, start) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    assert_eq!(receipt.outcome(), None);
    staged.release(vec![]).unwrap();
    staged.reap(
        move || started.send(reader.wait_for_outcome()).unwrap(),
        move |status| ended.send(status).unwrap(),
    );
    assert_eq!(
        start.recv_timeout(Duration::from_secs(3)).unwrap(),
        StartOutcome::Executed
    );
    assert_eq!(receipt.outcome(), Some(StartOutcome::Executed));
    assert!(matches!(end.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(matches!(
        super::super::read_reply(&client).unwrap(),
        Reply::Started { .. }
    ));
    client.write_all(&[libc::SIGTERM as u8]).unwrap();
    assert!(end.recv_timeout(Duration::from_secs(3)).unwrap().is_some());
}

#[test]
fn start_receipt_distinguishes_refusal_from_a_lost_supervisor() {
    for (byte, expected) in [
        (Some(2), StartOutcome::ApprovedNotExecuted),
        (None, StartOutcome::OutcomeUnknown),
    ] {
        let (socket, mut supervisor) = UnixStream::pair().unwrap();
        let receipt = Receipt {
            socket,
            outcome: Mutex::new(None),
        };
        assert_eq!(receipt.outcome(), None);
        if let Some(byte) = byte {
            supervisor.write_all(&[byte]).unwrap();
            assert_eq!(
                receipt.outcome(),
                Some(expected),
                "status can read the byte first"
            );
        }
        drop(supervisor);
        assert_eq!(receipt.wait_for_outcome(), expected);
    }
}

#[test]
fn closed_gate_and_replaced_executable_do_not_start() {
    let fixture = Fixture::new(": > did-run");
    let (staged, mut client) = fixture.stage();
    let (tx, rx) = mpsc::channel();
    // Drop the gate without using Staged::drop's child.kill path.
    staged.reap(
        || {},
        move |status| {
            tx.send(status.is_some_and(|status| status.success()))
                .unwrap()
        },
    );
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert!(!rx.recv_timeout(Duration::from_secs(3)).unwrap());
    assert!(!fixture.root.path().join("did-run").exists());
    let (mut staged, client) = fixture.stage();
    fs::write(&fixture.executable, "#!/bin/sh\n: > replacement-ran\n").unwrap();
    staged.release(vec![]).unwrap();
    assert_eq!(super::super::read_reply(&client).unwrap(), Reply::Refused { reason: Stop::Line {
        line: "`vercel` changed after the person was asked, so it didn't start. Start it again to ask again.".into()
    }});
    assert!(!fixture.root.path().join("did-run").exists());
    assert!(!fixture.root.path().join("replacement-ran").exists());
    staged.reap(|| {}, |_| {});
}

#[test]
fn forwarded_signal_and_disconnect_end_the_program() {
    let fixture = Fixture::new("exec /bin/sleep 30");
    let (mut staged, mut client) = fixture.stage();
    staged.release(vec![]).unwrap();
    assert!(matches!(
        super::super::read_reply(&client).unwrap(),
        Reply::Started { .. }
    ));
    client.write_all(&[libc::SIGTERM as u8]).unwrap();
    assert_eq!(
        super::super::read_reply(&client).unwrap(),
        Reply::Ended {
            result: End::Signal {
                signal: libc::SIGTERM
            }
        }
    );
    staged.reap(|| {}, |_| {});

    let fixture = Fixture::new("trap '' TERM; echo $$ > pid; exec /bin/sleep 30");
    let (mut staged, client) = fixture.stage();
    let supervisor_pid = staged.pid;
    staged.release(vec![]).unwrap();
    assert!(matches!(
        super::super::read_reply(&client).unwrap(),
        Reply::Started { .. }
    ));
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid_path = fixture.root.path().join("pid");
    while !pid_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pid_path.exists());
    let (tx, rx) = mpsc::channel();
    staged.reap(
        || {},
        move |status| {
            tx.send(status.is_some_and(|status| status.success()))
                .unwrap()
        },
    );
    let started = Instant::now();
    drop(client);
    assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(started.elapsed() >= DISCONNECT_GRACE);
    assert!(aft_base::process::group_exited(supervisor_pid as i32));
}

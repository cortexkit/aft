use super::*;

#[test]
fn killed_program_door_supervisor_also_ends_the_direct_program() {
    let fixture = Fixture::new("echo $$ > pid; exec /bin/sleep 30");
    let (mut staged, client) = fixture.stage();
    staged.release(vec![]).unwrap();
    assert!(matches!(
        super::super::super::read_reply(&client).unwrap(),
        Reply::Started { .. }
    ));
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid_path = fixture.root.path().join("pid");
    let program = loop {
        if let Ok(pid) = fs::read_to_string(&pid_path).map(|text| text.trim().parse::<u32>()) {
            if let Ok(pid) = pid {
                break pid;
            }
        }
        assert!(Instant::now() < deadline, "program did not publish its PID");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_ne!(program, staged.pid);
    assert!(!aft_base::process::has_exited(program));
    staged.child.as_mut().unwrap().kill().unwrap();
    let (tx, rx) = mpsc::channel();
    staged.reap(
        || {},
        move |status| tx.send(status.unwrap().signal()).unwrap(),
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        Some(libc::SIGKILL)
    );
    assert!(super::super::super::read_reply(&client).is_err());
    let deadline = Instant::now() + Duration::from_secs(3);
    while !aft_base::process::has_exited(program) {
        assert!(
            Instant::now() < deadline,
            "direct program outlived its killed supervisor"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

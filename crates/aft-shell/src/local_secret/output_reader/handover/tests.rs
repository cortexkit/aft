use super::*;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::Child;
use std::process::{Command, Stdio};
use std::thread;

const COOKIE: Cookie = [42; 32];
const SETUP_BYTES: &[u8] = b"opaque proxy setup";
const MASK: &[u8] = b"value already known to the scrubber";
const RESTART_OWNER: &str = "AFT_RESTART_TEST_OWNER";
const UNINVITED: &str = "AFT_RESTART_TEST_UNINVITED";

#[test]
fn handover_parent_process_fixture() {
    let Some(address) = std::env::var_os(RESTART_OWNER) else {
        return;
    };
    let address = PathBuf::from(address);
    let lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(address.join("owner-lock"))
        .unwrap();
    let open = |name| File::create(address.join(name)).unwrap();
    let mut started = super::super::spawn([open("owner-out"), open("owner-err")], lock).unwrap();
    let Some(reader) = super::super::peer_birth_for_test(started.child.id()) else {
        let _ = started.child.kill();
        let _ = started.child.wait();
        println!("PEER_BIRTH_UNAVAILABLE");
        return;
    };
    let leader = Command::new("/bin/sleep")
        .arg("30")
        .stdout(started.writers[0].try_clone().unwrap())
        .stderr(started.writers[1].try_clone().unwrap())
        .spawn()
        .unwrap();
    let leader_id = ProcessIdentity::from_peer_pid(leader.id()).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let lease = started
        .control
        .install_handover(Bootstrap {
            socket: &address.join("real.sock"),
            cookie: &COOKIE,
            leader: leader_id,
            agent_directory: None,
            material: Material {
                bytes: Zeroizing::new(SETUP_BYTES.to_vec()),
                descriptors: vec![listener.into()],
            },
        })
        .unwrap();
    writeln!(
        std::io::stdout(),
        "READY {} {} {} {port}",
        reader.pid,
        reader.start_time,
        leader.id()
    )
    .unwrap();
    let mut pipe = std::io::stdin().lock();
    let mut byte = [0];
    let _ = pipe.read(&mut byte);
    drop((lease, started));
}

#[test]
fn handover_reader_retains_queue_after_original_owner_is_killed() {
    process_restart(true);
}

#[test]
fn handover_reader_retains_queue_after_original_owner_exits() {
    process_restart(false);
}

fn process_restart(kill: bool) {
    use std::io::BufRead as _;
    let dir = tempfile::Builder::new()
        .prefix("aft-ho-")
        .tempdir_in(crate::local_secret::helper::socket_parent())
        .unwrap();
    let mut owner = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "local_secret::output_reader::handover::tests::handover_parent_process_fixture",
            "--nocapture",
        ])
        .env(RESTART_OWNER, dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(owner.stdout.take().unwrap());
    let ready = loop {
        let mut line = String::new();
        assert_ne!(
            stdout.read_line(&mut line).unwrap(),
            0,
            "owner exited before offering the listener"
        );
        if line.starts_with("READY ") {
            break line;
        }
        if line.trim_end() == "PEER_BIRTH_UNAVAILABLE" {
            assert!(owner.wait().unwrap().success());
            eprintln!("skipped: the test host does not expose a hardened peer's process birth");
            return;
        }
    };
    let fields = ready
        .split_ascii_whitespace()
        .skip(1)
        .map(|field| field.parse::<u64>().unwrap())
        .collect::<Vec<_>>();
    let [pid, start_time, leader, port] = <[_; 4]>::try_from(fields).unwrap();
    struct KillLeader(i32);
    impl Drop for KillLeader {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }
    let _leader = KillLeader(i32::try_from(leader).unwrap());
    if kill {
        owner.kill().unwrap();
    } else {
        drop(owner.stdin.take());
    }
    assert_eq!(owner.wait().unwrap().success(), !kill);
    drop(stdout);
    let stranger = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "local_secret::output_reader::handover::tests::handover_uninvited_process_fixture",
            "--nocapture",
        ])
        .env(UNINVITED, dir.path().join("real.sock"))
        .output()
        .unwrap();
    assert!(
        stranger.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&stranger.stdout),
        String::from_utf8_lossy(&stranger.stderr)
    );
    assert!(String::from_utf8_lossy(&stranger.stdout).contains("unauthenticated peer refused"));
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, u16::try_from(port).unwrap()));
    let client = TcpStream::connect_timeout(&address, LIMIT).unwrap();
    let (mut material, lease) = take(
        &dir.path().join("real.sock"),
        &COOKIE,
        ProcessIdentity {
            pid: u32::try_from(pid).unwrap(),
            start_time,
        },
    )
    .unwrap();
    assert_eq!(&material.bytes[..], SETUP_BYTES);
    let listener = TcpListener::from(material.descriptors.pop().unwrap());
    listener.set_nonblocking(true).unwrap();
    let (_, accepted) = listener.accept().unwrap();
    assert_eq!(accepted, client.local_addr().unwrap());
    lease.stop();
}

#[test]
fn handover_uninvited_process_fixture() {
    let Some(address) = std::env::var_os(UNINVITED) else {
        return;
    };
    let stream = UnixStream::connect(address).unwrap();
    let exchange = Exchange::new(&stream, LIMIT);
    let mut hello = [0; 33];
    hello[0] = VERSION;
    exchange.write(&hello).unwrap();
    exchange.read(&mut [0; 32]).unwrap();
    exchange.write(&[0; 32]).unwrap();
    assert_eq!(
        exchange.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    println!("unauthenticated peer refused");
}

struct Fixture {
    reader: ProcessIdentity,
    child: Child,
    socket: PathBuf,
    lease: Option<Lease>,
    address: SocketAddr,
    writers: [File; 2],
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Option<Self> {
        Self::with_leader(std::process::id())
    }

    fn with_leader(pid: u32) -> Option<Self> {
        Self::with_agent(pid, None)
    }

    fn with_agent(pid: u32, agent: Option<&Path>) -> Option<Self> {
        let directory = tempfile::Builder::new()
            .prefix("aft-ho-")
            .tempdir_in(crate::local_secret::helper::socket_parent())
            .unwrap();
        let socket = directory.path().join("reader.sock");
        let lock_path = directory.path().join("lock");
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let open = |name| File::create(directory.path().join(name)).unwrap();
        let mut started = super::super::spawn([open("out"), open("err")], lock).unwrap();
        let Some(reader) = super::super::peer_birth_for_test(started.child.id()) else {
            let _ = started.child.kill();
            let _ = started.child.wait();
            return None;
        };
        started
            .control
            .install("aabbccddeeff00112233445566778899", MASK)
            .unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let leader = ProcessIdentity::from_peer_pid(pid).unwrap();
        let lease = started
            .control
            .install_handover(Bootstrap {
                socket: &socket,
                cookie: &COOKIE,
                leader,
                agent_directory: agent,
                material: Material {
                    bytes: Zeroizing::new(SETUP_BYTES.to_vec()),
                    descriptors: vec![listener.into()],
                },
            })
            .unwrap();
        Some(Self {
            reader,
            socket,
            lease: Some(lease),
            address,
            child: started.child,
            writers: started.writers,
            directory,
        })
    }

    fn take(&self) -> (Material, Lease) {
        take(&self.socket, &COOKIE, self.reader).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn handover_keeps_the_same_tcp_queue_across_two_restarts_without_exporting_masks() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    for _ in 0..2 {
        // The socket has no accepting daemon, but the client can join its queue.
        drop(fixture.lease.take());
        let client = TcpStream::connect_timeout(&fixture.address, LIMIT).unwrap();
        let (mut material, lease) = fixture.take();
        assert_eq!(&material.bytes[..], SETUP_BYTES);
        let listener = TcpListener::from(material.descriptors.pop().unwrap());
        assert!(material.descriptors.is_empty());
        listener.set_nonblocking(true).unwrap();
        let (_, accepted) = listener.accept().unwrap();
        assert_eq!(accepted, client.local_addr().unwrap());
        fixture.lease = Some(lease);
    }
    fixture.lease.take().unwrap().stop();
    wait_for_closed(&fixture);
}

#[test]
fn handover_refuses_wrong_record_and_unknown_version_without_consuming_the_offer() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    drop(fixture.lease.take());
    let wrong = ProcessIdentity {
        start_time: fixture.reader.start_time + 1,
        ..fixture.reader
    };
    assert!(
        matches!(take(&fixture.socket, &COOKIE, wrong), Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(
        matches!(take(&fixture.socket, &[99; 32], fixture.reader), Err(error) if error.kind() == io::ErrorKind::UnexpectedEof)
    );
    let unknown = UnixStream::connect(&fixture.socket).unwrap();
    let exchange = Exchange::new(&unknown, LIMIT);
    let mut hello = [0; 33];
    hello[0] = VERSION + 1;
    exchange.write(&hello).unwrap();
    assert_eq!(
        exchange.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    let (material, lease) = fixture.take();
    assert_eq!(&material.bytes[..], SETUP_BYTES);
    drop((material, lease));
    File::create(fixture.socket.with_file_name(RETRACT)).unwrap();
    wait_for_closed(&fixture);
}

#[test]
fn handover_dead_reader_cannot_admit_a_takeover() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.child.kill().unwrap();
    fixture.child.wait().unwrap();
    assert!(take(&fixture.socket, &COOKIE, fixture.reader).is_err());
    assert!(TcpStream::connect_timeout(&fixture.address, LIMIT).is_err());
}

#[test]
fn handover_silent_same_user_peer_does_not_stall_masked_output() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    drop(fixture.lease.take());
    let silent = UnixStream::connect(&fixture.socket).unwrap();
    let exchange = Exchange::new(&silent, LIMIT);
    let mut hello = [0; 33];
    hello[0] = VERSION;
    exchange.write(&hello).unwrap();
    // Let the reader accept the peer, then hold it in the handshake.
    exchange.read(&mut [0; 32]).unwrap();
    fixture.writers[0].write_all(MASK).unwrap();
    fixture.writers[0].write_all(&[b'.'; 256]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let visible = std::fs::read(fixture.directory.path().join("out")).unwrap();
        if visible.ends_with(&[b'.'; 32]) {
            assert!(!visible.windows(MASK.len()).any(|window| window == MASK));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "masking waited for an unauthenticated peer"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(silent);
    let (material, lease) = fixture.take();
    assert_eq!(&material.bytes[..], SETUP_BYTES);
    drop(material);
    lease.stop();
}

#[test]
fn handover_command_exit_revokes_even_if_somebody_still_holds_output_pipes() {
    let mut leader = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let fixture = Fixture::with_leader(leader.id());
    leader.kill().unwrap();
    leader.wait().unwrap();
    if let Some(fixture) = fixture {
        wait_for_closed(&fixture);
    }
}

#[test]
fn handover_retraction_cannot_revoke_a_winning_recovery() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    drop(fixture.lease.take());
    let (material, winner) = fixture.take();
    drop(material);
    let retract = fixture.socket.with_file_name(RETRACT);
    File::create(&retract).unwrap();
    // Let the output reader observe the stale failure while the winner holds
    // the lease, then hand the same listener over once more.
    let deadline = Instant::now() + LIMIT;
    while retract.exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture.socket.exists());
    drop(winner);
    let (material, next) = fixture.take();
    assert_eq!(&material.bytes[..], SETUP_BYTES);
    drop(material);
    next.stop();
    wait_for_closed(&fixture);
}

fn wait_for_closed(fixture: &Fixture) {
    let deadline = Instant::now() + LIMIT;
    while fixture.socket.exists() {
        assert!(Instant::now() < deadline, "reader still offers sign-ins");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(TcpStream::connect_timeout(&fixture.address, LIMIT).is_err());
}

#[test]
fn handover_agent_path_survives_closed_output_only_while_claimed() {
    let root = crate::local_secret::helper::local_secret_temp_root().unwrap();
    for claimed in [true, false] {
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let agent = root.join(format!("aft-secret-{:032x}", u128::from_be_bytes(id)));
        std::fs::create_dir(&agent).unwrap();
        let socket = agent.join("agent.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let Some(mut fixture) = Fixture::with_agent(std::process::id(), Some(&agent)) else {
            std::fs::remove_dir_all(&agent).unwrap();
            return;
        };
        assert!(UnixStream::connect(&socket).is_ok());
        if !claimed {
            drop(fixture.lease.take());
        }
        for writer in &mut fixture.writers {
            *writer = File::open("/dev/null").unwrap();
        }
        let deadline = Instant::now() + LIMIT;
        while fixture.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "reader did not exit after both pipes closed"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let reached = UnixStream::connect(&socket).is_ok();
        if agent.exists() {
            std::fs::remove_dir_all(&agent).unwrap();
        }
        assert_eq!(reached, claimed);
    }
}

#[test]
fn handover_unclaimed_listener_expires_after_the_lease_ends() {
    assert_eq!(UNCLAIMED_LIMIT, Duration::from_secs(300));
    let directory = tempfile::Builder::new()
        .prefix("aft-ho-")
        .tempdir_in(crate::local_secret::helper::socket_parent())
        .unwrap();
    let path = directory.path().join("reader.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = tcp.local_addr().unwrap();
    let (own, active) = UnixStream::pair().unwrap();
    let (_wake, worker_wake) = UnixDatagram::pair().unwrap();
    worker_wake.set_nonblocking(true).unwrap();
    let offer = HeldOffer {
        listener,
        path: path.clone(),
        alias: None,
        agent_directory: None,
        leader: ProcessIdentity::from_peer_pid(std::process::id()).unwrap(),
        active: Some(active),
        next_attempt: Instant::now(),
        cookie: Zeroizing::new(COOKIE),
        material: Material {
            bytes: Zeroizing::new(Vec::new()),
            descriptors: vec![tcp.into()],
        },
    };
    let worker = thread::spawn(move || offer.serve(&worker_wake, Duration::from_millis(100)));
    receive_ready(&Exchange::new(&own, LIMIT)).unwrap();
    let client = TcpStream::connect_timeout(&address, LIMIT).unwrap();
    drop((client, own));
    let deadline = Instant::now() + LIMIT;
    while !worker.is_finished() {
        assert!(
            Instant::now() < deadline,
            "orphaned listener did not expire"
        );
        thread::sleep(Duration::from_millis(10));
    }
    worker.join().unwrap();
    assert!(!path.exists());
    assert!(TcpStream::connect_timeout(&address, LIMIT).is_err());
}

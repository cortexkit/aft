use super::*;
use crate::local_secret::caller::{CallSession, ProcessIdentity};
use crate::local_secret::helper::{Handler, Listener};
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A process that leads a session of its own until the test drops it.
struct Process(Child);

impl Process {
    fn start(own_session: bool) -> Self {
        let mut command = Command::new("/bin/sleep");
        command.arg("60").stdin(Stdio::null()).stdout(Stdio::null());
        if own_session {
            // SAFETY: the closure makes one call that is allowed after a fork.
            unsafe {
                command.pre_exec(|| match libc::setsid() {
                    -1 => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                });
            }
        }
        Self(command.spawn().unwrap())
    }

    fn pidfd(&self) -> OwnedFd {
        pidfd(self.0.id())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pidfd(pid: u32) -> OwnedFd {
    // SAFETY: the call returns a new descriptor or an error.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        OwnedFd::from_raw_fd(fd as RawFd)
    }
}

/// Sends as the launcher's service does.
fn send(channel: &OwnedFd, text: &str, descriptors: &[&OwnedFd]) {
    let numbers: Vec<RawFd> = descriptors.iter().map(|fd| fd.as_raw_fd()).collect();
    let mut part = libc::iovec {
        iov_base: text.as_ptr().cast_mut().cast(),
        iov_len: text.len(),
    };
    let size = size_of_val(&numbers[..]);
    let mut control = [0_u64; 32];
    // SAFETY: the message describes live buffers, and `control` has room for the
    // header and all numbers.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        if !numbers.is_empty() {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(size as u32) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size as u32) as _;
            std::ptr::copy_nonoverlapping(
                numbers.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                size,
            );
        }
        let sent = libc::sendmsg(channel.as_raw_fd(), &message, 0);
        assert_eq!(sent, text.len() as isize, "{}", io::Error::last_os_error());
    }
}

fn pair() -> (UnixStream, OwnedFd) {
    let (programs, agents) = UnixStream::pair().unwrap();
    programs
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    (programs, agents.into())
}

/// Whether nobody holds the other end any more.
fn closed(mut stream: &UnixStream) -> bool {
    matches!(stream.read(&mut [0]), Ok(0))
}

fn raw_channel() -> (OwnedFd, OwnedFd) {
    let runtime = runtime();
    let _entered = runtime.enter();
    let (channel, launchers) = channel().unwrap();
    (channel.0.unwrap().into_inner(), launchers)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn close_on_exec(fd: &impl AsRawFd) -> bool {
    // SAFETY: this only reads the flags of a live descriptor.
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
}

#[test]
fn a_message_gives_the_connection_and_its_process() {
    let (own, launchers) = raw_channel();
    assert!(close_on_exec(&own) && close_on_exec(&launchers));
    let process = Process::start(false);
    let pid = process.0.id();
    let (mut programs, agents) = pair();
    send(
        &launchers,
        &format!("ck-peer/1 0 {pid}"),
        &[&agents, &process.pidfd()],
    );
    drop(agents);
    let Message::Connection(mut announced) = receive(&own).unwrap() else {
        panic!("a valid message was refused")
    };
    assert_eq!(announced.pid, pid);
    assert!(close_on_exec(&announced.stream) && close_on_exec(&announced.process));
    programs.write_all(b"hello").unwrap();
    let mut hello = [0; 5];
    announced.stream.read_exact(&mut hello).unwrap();
    assert_eq!(&hello, b"hello");
    assert!(lives(&announced.process));
    drop(process);
    assert!(!lives(&announced.process));

    // Nothing waits for a message, and the end is told apart from both.
    let nothing = receive(&own).unwrap_err();
    assert_eq!(nothing.kind(), io::ErrorKind::WouldBlock);
    drop(launchers);
    // Tests run at the same time in this process. When one of them forks, the child has
    // copies of all descriptors, this end too, until it starts its program.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let end = loop {
        match receive(&own) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the channel never ended"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            received => break received.unwrap(),
        }
    };
    assert!(matches!(end, Message::End));
}

#[test]
fn anything_else_is_refused_and_leaves_no_descriptor_open() {
    let (own, launchers) = raw_channel();
    let process = Process::start(false);
    let other = Process::start(false);
    let gone = {
        let gone = Process::start(false);
        (gone.0.id(), gone.pidfd())
    };
    let pid = process.0.id();
    let valid = format!("ck-peer/1 0 {pid}");
    let proof = process.pidfd();
    let null: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
    let datagrams: OwnedFd = std::os::unix::net::UnixDatagram::unbound().unwrap().into();
    let network: OwnedFd = std::net::TcpListener::bind("127.0.0.1:0").unwrap().into();

    let long = format!("{valid}{}", " ".repeat(LONGEST_MESSAGE));
    for text in [
        "",
        "ck-peer/1",
        &format!("ck-peer/1 +1 {pid}"),
        &format!("ck-peer/1 00 {pid}"),
        &format!("ck-peer/2 0 {pid}"),
        &format!("ck-peer/1 0 +{pid}"),
        &format!("ck-peer/1 0 0{pid}"),
        &format!("ck-peer/1 0 -{pid}"),
        &format!("ck-peer/1 0 {pid}\n"),
        &format!("ck-peer/1 0 {pid} "),
        &format!("ck-peer/1 0 {pid} 1"),
        "ck-peer/1 0 0",
        "ck-peer/1 0 4294967296",
        &format!("ck-peer/1 0 {}", other.0.id()),
        &long,
    ] {
        let (programs, agents) = pair();
        send(&launchers, text, &[&agents, &proof]);
        drop(agents);
        assert!(
            matches!(receive(&own).unwrap(), Message::Malformed),
            "{text:?}"
        );
        assert!(closed(&programs), "{text:?}");
    }

    let refused = |case: &str, text: &str, others: &[&OwnedFd], first: bool| {
        let (programs, agents) = pair();
        let mut descriptors = others.to_vec();
        descriptors.insert(if first { 0 } else { others.len() }, &agents);
        send(&launchers, text, &descriptors);
        drop(descriptors);
        drop(agents);
        assert!(
            matches!(receive(&own).unwrap(), Message::Malformed),
            "{case}"
        );
        assert!(closed(&programs), "{case}");
    };
    refused("no pidfd", &valid, &[], true);
    refused("one more", &valid, &[&proof, &null], true);
    refused("more than fit", &valid, &[&proof; 40], true);
    refused("the wrong order", &valid, &[&proof], false);
    refused("no pidfd in its place", &valid, &[&null], true);
    refused("another process", &valid, &[&other.pidfd()], true);
    let ended = format!("ck-peer/1 0 {}", gone.0);
    refused("a process that has ended", &ended, &[&gone.1], true);
    send(&launchers, &valid, &[]);
    assert!(matches!(receive(&own).unwrap(), Message::Malformed));
    for wrong in [&null, &datagrams, &network] {
        send(&launchers, &valid, &[wrong, &proof]);
        assert!(matches!(receive(&own).unwrap(), Message::Malformed));
    }

    // The channel still works after all of these.
    let (_programs, agents) = pair();
    send(&launchers, &valid, &[&agents, &proof]);
    assert!(matches!(receive(&own).unwrap(), Message::Connection(_)));
}

struct Agent {
    listener: Listener,
    launchers: OwnedFd,
    served: Arc<AtomicUsize>,
    leader: Process,
    _directory: tempfile::TempDir,
}

/// The production listener with a handler that answers one byte with another.
fn agent() -> Agent {
    let directory = tempfile::tempdir().unwrap();
    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    let handler: Handler = Arc::new(move |mut connection| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            loop {
                connection.read_exact(&mut [0]).await?;
                connection.send(b"!").await?;
            }
        })
    });
    let check = Arc::new(|_: &_, _: &_| Ok(()));
    let root = directory.path().canonicalize().unwrap();
    let listener = Listener::bind(&root, Program::Ssh, check, handler).unwrap();
    Agent {
        launchers: listener.launchers_end().unwrap(),
        listener,
        served,
        leader: Process::start(true),
        _directory: directory,
    }
}

impl Agent {
    fn arm(&self) {
        let leader = ProcessIdentity::of_spawned(&self.leader.0, Program::Ssh).unwrap();
        // SAFETY: the call has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let session = CallSession::new(leader, uid, Program::Ssh).unwrap();
        self.listener.arm(session).unwrap();
    }

    fn announce(&self, process: &Process) -> UnixStream {
        let (programs, agents) = pair();
        send(
            &self.launchers,
            &format!("ck-peer/1 0 {}", process.0.id()),
            &[&agents, &process.pidfd()],
        );
        programs
    }
}

fn answered(mut stream: &UnixStream) -> bool {
    let _ = stream.write_all(b"?");
    matches!(stream.read(&mut [0]), Ok(1))
}

#[test]
fn the_listener_judges_an_announced_process_as_one_that_connects() {
    let agent = agent();
    // Until the command has started there is no session to belong to.
    assert!(!answered(&agent.announce(&agent.leader)));
    agent.arm();
    let outside = Process::start(true);
    assert!(!answered(&agent.announce(&outside)));
    assert_eq!(agent.served.load(Ordering::SeqCst), 0);

    // This process connects itself, as the launcher's service would to a listed
    // name. The kernel names it, and it isn't in the command's session.
    let direct = UnixStream::connect(agent.listener.endpoint()).unwrap();
    direct
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert!(!answered(&direct));
    assert_eq!(agent.served.load(Ordering::SeqCst), 0);

    // A wrong message in between takes nothing from the next one.
    send(&agent.launchers, "ck-peer/1 7 1", &[]);
    let accepted = agent.announce(&agent.leader);
    assert!(answered(&accepted));
    assert!(answered(&accepted));
    assert_eq!(agent.served.load(Ordering::SeqCst), 1);

    agent.listener.revoke();
    assert!(!answered(&accepted));
}

#[test]
fn the_end_of_the_channel_keeps_the_listener_and_its_connections() {
    let agent = agent();
    agent.arm();
    assert!(
        agent.listener.launchers_end().is_none(),
        "AFT keeps the launcher's end after the start"
    );
    let accepted = agent.announce(&agent.leader);
    assert!(answered(&accepted));
    let Agent {
        listener,
        launchers,
        leader,
        ..
    } = agent;
    drop(launchers);
    std::thread::sleep(Duration::from_millis(100));
    assert!(listener.endpoint().exists());
    assert!(answered(&accepted));
    // The leader's end closes everything, as for a connection to the path.
    drop(leader);
    assert!(!answered(&accepted));
}

#[test]
fn the_channel_goes_with_the_listener() {
    let agent = agent();
    let launchers = agent.launchers.try_clone().unwrap();
    drop(agent);
    let mut state = libc::pollfd {
        fd: launchers.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: the pointer and the count describe `state`.
    assert_eq!(unsafe { libc::poll(&mut state, 1, 10_000) }, 1);
    assert_ne!(state.revents & libc::POLLHUP, 0);
}

#[test]
fn program_door_routes_only_to_the_listener_at_the_announced_index() {
    let ssh = agent();
    ssh.arm();
    let door = Listener::bind(
        ssh._directory.path(),
        Program::Git,
        Arc::new(|_, _| Ok(())),
        Arc::new(|mut connection| Box::pin(async move { connection.send(b"D").await })),
    )
    .unwrap();
    let leader = ProcessIdentity::of_spawned(&ssh.leader.0, Program::Git).unwrap();
    // SAFETY: the call has no preconditions.
    let uid = unsafe { libc::geteuid() };
    door.arm(CallSession::new(leader, uid, Program::Git).unwrap())
        .unwrap();
    let channel = route(vec![ssh.listener.announced_inbox(), door.announced_inbox()]).unwrap();
    let announce = |index| {
        let (client, helper) = pair();
        send(
            &channel,
            &format!("ck-peer/1 {index} {}", leader.pid),
            &[&helper, &ssh.leader.pidfd()],
        );
        client
    };
    let answer = |mut client: UnixStream| {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        byte[0]
    };
    let mut ssh_connection = announce(0);
    ssh_connection.write_all(b"?").unwrap();
    assert_eq!(answer(announce(1)), b'D');
    assert_eq!(answer(ssh_connection), b'!');
    assert!(closed(&announce(2)));
    assert_eq!(ssh.served.load(Ordering::SeqCst), 1);

    ssh.listener.revoke();
    assert_eq!(answer(announce(1)), b'D');
    assert!(closed(&announce(0)));
}

#[test]
fn program_door_drops_full_and_closed_mailboxes_without_blocking_others() {
    let (ssh, mut ssh_inbox) = mpsc::channel(1);
    let (door, mut door_inbox) = mpsc::channel(1);
    let channel = route(vec![ssh, door]).unwrap();
    let caller = Process::start(false);
    let announce = |index| {
        let (client, helper) = pair();
        send(
            &channel,
            &format!("ck-peer/1 {index} {}", caller.0.id()),
            &[&helper, &caller.pidfd()],
        );
        client
    };
    let first = announce(0);
    let not_queued = announce(0);
    let delivered_to_door = announce(1);
    assert!(closed(&not_queued));
    runtime().block_on(async {
        let accepted = tokio::time::timeout(Duration::from_secs(10), door_inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(accepted.index, 1);
    });
    assert!(closed(&delivered_to_door));
    assert_eq!(ssh_inbox.try_recv().unwrap().index, 0);
    assert!(closed(&first));
    drop(ssh_inbox);
    assert!(closed(&announce(0)));
}

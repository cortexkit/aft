//! Which local sockets a command reaches without bubblewrap. There the launcher also
//! stays between AFT and the command, so these tests check that exit codes, signals,
//! Stop and time limits work as they do without a sandbox.

use super::{isolated, launch, path_arg, socket};
use aft_base::config::SandboxMode;
use aft_engine::bash_background::BgTaskStatus;
use aft_engine::sandbox_spawn::SpawnPlan;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LEVELS: [SandboxMode; 3] = [
    SandboxMode::Credentials,
    SandboxMode::Standard,
    SandboxMode::Strict,
];

/// Stands in for a program outside the sandbox and counts who connects.
struct Server(Arc<AtomicUsize>);

impl Server {
    fn at(path: &Path) -> Self {
        Self::on(UnixListener::bind(path).unwrap())
    }

    fn on(listener: UnixListener) -> Self {
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        std::thread::spawn(move || {
            while listener.accept().is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        Self(count)
    }

    fn connections(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    /// Wait until exactly this many have connected. The command can end before the
    /// server's thread has counted its last connection.
    fn wait_for(&self, connections: usize, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.connections() < connections && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(self.connections(), connections, "{label}");
    }
}

/// Prints `REACHED <name>` or `REFUSED <name> <error number>`.
fn connect(name: &str, address: &str) -> String {
    let program = format!(
        "import socket\ns = socket.socket(socket.AF_UNIX)\ntry:\n    s.connect('{address}')\n    print('REACHED {name}')\nexcept OSError as error:\n    print('REFUSED {name}', error.errno)"
    );
    format!("/usr/bin/python3 -I -B -c {}\n", super::quote(&program))
}

fn assert_line(transcript: &str, line: &str, label: &str) {
    assert!(
        transcript.lines().any(|found| found.trim_end() == line),
        "{label}: no {line:?} in {transcript}"
    );
}

fn assert_backend(transcript: &str, stock: bool, label: &str) {
    if stock {
        assert!(
            transcript.contains("(bubblewrap unavailable; using direct Landlock)"),
            "{label}: {transcript}"
        );
        assert_line(transcript, "sandbox-launch: local_sockets=served", label);
    } else {
        assert!(
            transcript.contains(" backend=bwrap"),
            "{label}: {transcript}"
        );
        assert!(
            !transcript.contains("local_sockets="),
            "{label}: {transcript}"
        );
    }
}

#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_local_sockets_head() {
    isolated(
        "local_sockets::stock_landlock_fallback_local_sockets_head",
        false,
        |root| reach(root, false),
    );
}

#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_local_sockets_worker() {
    isolated(
        "local_sockets::stock_landlock_fallback_local_sockets_worker",
        false,
        |root| reach(root, true),
    );
}

fn reach(root: &Path, worker: bool) {
    let shell = launch::Shell::new(root, worker);
    for folder in ["session", "project2"] {
        std::fs::create_dir(root.join(folder)).unwrap();
    }
    let outside = Server::at(&root.join("session/bus"));
    let beside = Server::at(&root.join("project2/server"));
    let project = Server::at(&root.join("project/server"));
    let link = root.join("project/link");
    std::os::unix::fs::symlink(root.join("session/bus"), &link).unwrap();
    let name = format!("aft-outside-{}-{worker}", std::process::id());
    let address = SocketAddr::from_abstract_name(&name).unwrap();
    let hidden = Server::on(UnixListener::bind_addr(&address).unwrap());

    for (number, mode) in LEVELS.into_iter().enumerate() {
        let label = format!("worker={worker} {mode}");
        let mut script = String::new();
        for (name, place) in [
            ("outside", root.join("session/bus")),
            ("beside", root.join("project2/server")),
            ("link", link.clone()),
            ("project", root.join("project/server")),
        ] {
            script.push_str(&connect(name, place.to_str().unwrap()));
        }
        script.push_str(&connect("abstract", &format!("\\0{name}")));
        // The rest of the script talks to a server in the task's own folder.
        let transcript = shell.run_task(mode, &script, true, None);
        assert_backend(&transcript, true, &label);
        for refused in ["outside", "beside", "link", "abstract"] {
            let line = format!("REFUSED {refused} {}", libc::EPERM);
            assert_line(&transcript, &line, &label);
        }
        assert_line(&transcript, "REACHED project", &label);
        assert_line(&transcript, socket::SUCCESS, &label);
        project.wait_for(number + 1, &label);
        for closed in [&outside, &beside, &hidden] {
            assert_eq!(closed.connections(), 0, "{label}");
        }
    }
}

/// Refuse one system call to this process and everything it starts, as a container
/// runtime does. AFT is this process, so its launchers are in that container too.
fn refuse_as_a_container_does(call: libc::c_long) {
    let step = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let mut filter = [
        // The number of the call comes first in what the filter sees.
        step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        step(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            1,
            call as u32,
        ),
        step(libc::BPF_RET | libc::BPF_K, 0, 0, refused),
        step(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    let one: libc::c_ulong = 1;
    // SAFETY: both calls only take rights away from this process, and the filter
    // outlives them. The flag makes every thread have it.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, one, 0, 0, 0), 0);
        let mode = libc::SECCOMP_SET_MODE_FILTER;
        let flags = libc::SECCOMP_FILTER_FLAG_TSYNC;
        assert_eq!(libc::syscall(libc::SYS_seccomp, mode, flags, &program), 0);
        assert_eq!(libc::syscall(call, -1, -1, 0), -1);
    }
    let error = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(error, Some(libc::EPERM), "the filter doesn't work");
}

/// Docker refuses this call by default, and the launcher needs it to make a command's
/// connections. There a command must still have its network, as without the list.
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_in_a_container_that_refuses_the_service_its_calls() {
    isolated(
        "local_sockets::stock_landlock_fallback_in_a_container_that_refuses_the_service_its_calls",
        false,
        |root| {
            refuse_as_a_container_does(libc::SYS_pidfd_getfd);
            let shell = launch::Shell::new(root, false);
            let project = root.join("project/server");
            let server = Server::at(&project);
            let network = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = network.local_addr().unwrap().port();
            let network = std::thread::spawn(move || {
                (0..LEVELS.len()).for_each(|_| drop(network.accept().unwrap()));
            });
            for (number, mode) in LEVELS.into_iter().enumerate() {
                let label = mode.to_string();
                let script = format!(
                    "{}/usr/bin/python3 -I -B -c \"import socket; socket.create_connection(('127.0.0.1', {port})); print('REACHED network')\"\n",
                    connect("project", project.to_str().unwrap()),
                );
                let transcript = shell.run_task(mode, &script, true, None);
                for line in [
                    "sandbox-launch: local_sockets=unavailable reason=pidfd_getfd",
                    "REACHED project",
                    "REACHED network",
                    socket::SUCCESS,
                ] {
                    assert_line(&transcript, line, &label);
                }
                assert!(!transcript.contains("local_sockets=served"), "{transcript}");
                server.wait_for(number + 1, &label);
            }
            network.join().unwrap();
        },
    );
}

/// A known gap, not a promise: the list goes by names. A command that may write in
/// both places gives another program's socket a name in the project, and reaches it
/// there. Only sockets below `/run/user/<uid>` are recognized under a new name. Once
/// the launcher recognizes the others too, `REACHED moved` becomes `REFUSED` here.
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_gap_a_socket_linked_into_the_project_is_reached() {
    isolated(
        "local_sockets::stock_landlock_fallback_gap_a_socket_linked_into_the_project_is_reached",
        false,
        |root| {
            let shell = launch::Shell::new(root, false);
            std::fs::create_dir(root.join("session")).unwrap();
            for mode in LEVELS {
                let label = mode.to_string();
                let real = root.join(format!("session/{mode}"));
                let server = Server::at(&real);
                let here = root.join(format!("project/moved-{mode}"));
                let script = format!(
                    "ln {} {} && echo LINKED\n{}{}",
                    path_arg(&real),
                    path_arg(&here),
                    connect("real", real.to_str().unwrap()),
                    connect("moved", here.to_str().unwrap()),
                );
                let (_, transcript) = shell.finish_task(mode, &script, false);
                assert_backend(&transcript, true, &label);
                let line = format!("REFUSED real {}", libc::EPERM);
                assert_line(&transcript, &line, &label);
                // Strict lets the command write only in its own folders.
                let linked = mode != SandboxMode::Strict;
                assert_eq!(transcript.contains("LINKED"), linked, "{transcript}");
                assert_eq!(transcript.contains("REACHED moved"), linked, "{transcript}");
                server.wait_for(usize::from(linked), &label);
            }
        },
    );
}

/// A person can start an agent in the home folder, which is then its project. Many
/// programs keep sockets there, so none of them is opened. The command still runs,
/// and reaches the sockets in its own temporary folder.
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_home_as_the_project() {
    isolated(
        "local_sockets::stock_landlock_fallback_home_as_the_project",
        false,
        |root| {
            let home = root.join("home");
            let server = Server::at(&home.join("agent"));
            let shell = launch::Shell::in_checkout(root, home.clone(), false);
            let script = connect("home", home.join("agent").to_str().unwrap());
            let transcript = shell.run_task(SandboxMode::Standard, &script, true, None);
            assert_backend(&transcript, true, "home");
            let line = format!("REFUSED home {}", libc::EPERM);
            assert_line(&transcript, &line, "home");
            assert_line(&transcript, socket::SUCCESS, "home");
            assert_eq!(server.connections(), 0);
        },
    );
}

#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_missing_project_refuses_with_the_reason() {
    isolated(
        "local_sockets::stock_landlock_fallback_missing_project_refuses_with_the_reason",
        false,
        |root| {
            let shell = launch::Shell::new(root, false);
            let gone = root.join("gone");
            let task = shell.start_task(SandboxMode::Standard, "echo RAN", false, false, |plan| {
                let SpawnPlan::Launcher { profile, .. } = plan else {
                    panic!("{plan:?}")
                };
                let mounts = profile.linux_mounts.as_mut().unwrap();
                mounts.local_sockets.projects.push(gone.clone());
            });
            let (snapshot, transcript) = task.finish();
            assert!(snapshot.sandbox_unavailable, "{snapshot:?} {transcript}");
            let reason = format!("sandbox_unavailable: local_sockets: {}: ", gone.display());
            assert!(transcript.contains(&reason), "{transcript}");
            assert!(!transcript.contains("RAN"), "{transcript}");
        },
    );
}

#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_command_ends() {
    isolated(
        "local_sockets::stock_landlock_fallback_command_ends",
        false,
        |root| ends(root, true),
    );
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lane with active bubblewrap"]
fn role_matrix_command_ends() {
    isolated("local_sockets::role_matrix_command_ends", false, |root| {
        ends(root, false);
    });
}

fn ends(root: &Path, stock: bool) {
    let shell = launch::Shell::new(root, false).with_limit(Duration::from_secs(40));
    for (number, terminal) in [false, true].into_iter().enumerate() {
        for script in [
            "exit 0",
            "exit 7",
            // The launcher's own code for a refusal, here from the command.
            "exit 78",
            "kill -TERM $$",
            "kill -KILL $$",
        ] {
            let label = format!("terminal={terminal} {script}");
            let run = |mode| {
                let task = shell.start_task(mode, script, false, terminal, |_| {});
                task.finish()
            };
            let (expected, _) = run(SandboxMode::Off);
            let (snapshot, transcript) = run(SandboxMode::Standard);
            assert_eq!(
                snapshot.exit_code, expected.exit_code,
                "{label}: {snapshot:?}"
            );
            assert_eq!(snapshot.info.status, expected.info.status, "{label}");
            assert!(!snapshot.sandbox_unavailable, "{label}: {snapshot:?}");
            assert_backend(&transcript, stock, &label);
            if !terminal {
                let code = match script {
                    "kill -TERM $$" => 143,
                    "kill -KILL $$" => 137,
                    script => script["exit ".len()..].parse().unwrap(),
                };
                assert_eq!(snapshot.exit_code, Some(code), "{label}");
                // No part of the launcher counts as left behind by the command.
                let left = snapshot.live_descendants.as_deref();
                assert!(left.is_some_and(<[_]>::is_empty), "{label}: {snapshot:?}");
            }
        }
        stop(root, &shell, stock, terminal, number);
    }

    let left = "sleep 30 >/dev/null 2>&1 & exit 3";
    let (snapshot, _) = shell.finish_task(SandboxMode::Standard, left, false);
    assert_eq!(snapshot.exit_code, Some(3), "{snapshot:?}");
    let left = snapshot.live_descendants.as_deref().unwrap_or_default();
    let names: Vec<_> = left.iter().map(|process| process.comm.as_str()).collect();
    assert_eq!(names, ["sleep"], "{snapshot:?}");

    // The time limit ends a command that ignores the polite signal.
    let limit = Duration::from_secs(3);
    let shell = shell.with_limit(limit);
    let started = Instant::now();
    let pids = root.join("project/limit-pids");
    let script = format!("{}wait", stubborn(&pids));
    let task = shell.start_task(SandboxMode::Standard, &script, false, false, |_| {});
    let session = session_of(&pids);
    let (snapshot, _) = task.finish();
    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut, "{snapshot:?}");
    assert!(started.elapsed() < limit + Duration::from_secs(6));
    assert_gone(session, "time limit");
}

/// Without bubblewrap a part of the launcher runs beside what a command leaves behind,
/// and AFT leaves only that part out of its list. A leftover can't get out of the list by
/// calling itself what the launcher is called.
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_a_leftover_cannot_pose_as_the_launcher() {
    isolated(
        "local_sockets::stock_landlock_fallback_a_leftover_cannot_pose_as_the_launcher",
        false,
        leftover,
    );
}

/// In a container, AFT and its launcher have the system call filter of the container.
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_a_leftover_cannot_pose_as_the_launcher_in_a_container() {
    isolated(
        "local_sockets::stock_landlock_fallback_a_leftover_cannot_pose_as_the_launcher_in_a_container",
        false,
        |root| {
            refuse_as_a_container_does(libc::SYS_acct);
            leftover(root);
        },
    );
}

fn leftover(root: &Path) {
    let shell = launch::Shell::new(root, false);
    std::fs::write(
        root.join("project/sandbox-launch"),
        "import time\nopen('started', 'w').close()\ntime.sleep(30)\n",
    )
    .unwrap();
    // The arguments that the launcher has.
    let program = "import os, subprocess, time\n\
                   none = subprocess.DEVNULL\n\
                   subprocess.Popen(['aft', 'sandbox-launch'], executable='/usr/bin/python3', stdin=none, stdout=none, stderr=none)\n\
                   while not os.path.exists('started'): time.sleep(0.01)";
    let script = format!("/usr/bin/python3 -I -B -c {}", super::quote(program));
    let (snapshot, transcript) = shell.finish_task(SandboxMode::Standard, &script, false);
    assert_backend(&transcript, true, "leftover");
    let left = snapshot.live_descendants.as_deref().unwrap_or_default();
    let names: Vec<_> = left.iter().map(|process| process.argv0.as_str()).collect();
    assert_eq!(names, ["aft"], "{snapshot:?}");
}

/// Two processes that ignore every signal which can be ignored.
fn stubborn(pids: &Path) -> String {
    let temporary = pids.with_extension("part");
    format!(
        "trap '' TERM INT HUP QUIT\n\
         /usr/bin/python3 -I -B -c 'import time; time.sleep(60)' &\n\
         echo $$ $! > {0} && mv {0} {1}\n",
        path_arg(&temporary),
        path_arg(pids)
    )
}

/// The session of the processes in the file, once it is there.
fn session_of(pids: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = std::fs::read_to_string(pids) {
            let pids: Vec<i32> = text
                .split(' ')
                .map(|pid| pid.trim().parse().unwrap())
                .collect();
            // SAFETY: the calls only ask about processes.
            let sessions: Vec<_> = pids
                .iter()
                .map(|pid| unsafe { libc::getsid(*pid) })
                .collect();
            assert!(sessions[0] > 0 && sessions.iter().all(|id| *id == sessions[0]));
            return sessions[0];
        }
        assert!(Instant::now() < deadline, "{} never came", pids.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// No process of the session is left, also not the launcher's part of it.
fn assert_gone(session: i32, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let left: Vec<PathBuf> = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter(|entry| {
                let pid = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse().ok());
                // SAFETY: the call only asks about a process.
                pid.is_some_and(|pid: i32| unsafe { libc::getsid(pid) } == session)
            })
            .map(|entry| entry.path())
            .collect();
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "{label}: {left:?} still run");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stop(root: &Path, shell: &launch::Shell, stock: bool, terminal: bool, number: usize) {
    let mut endings = vec![("ignores", "wait")];
    if terminal && stock {
        // An interactive shell takes a process group of its own. The end of the
        // launcher's service ends it all the same.
        endings.push(("interactive", "exec /bin/bash --norc --noprofile -i"));
    }
    for (name, end) in endings {
        let label = format!("terminal={terminal} {name}");
        let pids = root.join(format!("project/{name}-{number}"));
        let script = format!("{}{end}", stubborn(&pids));
        let task = shell.start_task(SandboxMode::Standard, &script, false, terminal, |_| {});
        let session = session_of(&pids);
        // Leave the interactive shell time to take the terminal.
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        let snapshot = task.stop();
        assert!(started.elapsed() < Duration::from_secs(10), "{label}");
        assert_eq!(
            snapshot.info.status,
            BgTaskStatus::Killed,
            "{label}: {snapshot:?}"
        );
        assert_gone(session, &label);
    }

    // A command that cleans up when it is stopped still has its sockets.
    let label = format!("terminal={terminal} cleanup");
    let path = root.join(format!("project/cleanup-{number}"));
    let server = Server::at(&path);
    let pids = root.join(format!("project/cleanup-pids-{number}"));
    let done = root.join(format!("project/cleanup-done-{number}"));
    // In a terminal, Stop's TERM and the hang-up can both reach the shell's
    // group. The clean-up runs once and its own programs ignore the second one.
    let script = format!(
        "cleanup() {{\n[ -z \"$ran\" ] || return\nran=1\ntrap '' TERM HUP\n{}echo done > {}; exit 0; }}\ntrap cleanup TERM HUP\n\
         echo $$ $$ > {pids}.part && mv {pids}.part {pids}\n\
         while :; do sleep 0.05; done",
        connect("cleanup", path.to_str().unwrap()),
        path_arg(&done),
        pids = pids.display(),
    );
    let task = shell.start_task(SandboxMode::Standard, &script, false, terminal, |_| {});
    let session = session_of(&pids);
    task.stop();
    let (_, transcript) = task.finish();
    assert!(done.exists(), "{label}: the command couldn't clean up");
    assert_line(&transcript, "REACHED cleanup", &label);
    server.wait_for(1, &label);
    assert_gone(session, &label);
}

use super::*;
use aft::config::SandboxMode;
use aft::local_secret::caller::{CallSession, ProcessIdentity};
use aft::local_secret::helper::Listener;
use aft::local_secret::program_door::{self as door_protocol, Decision, EligibleDoor, Reply};
use aft::local_secret::refusal::Program;
use aft::sandbox_profile::{LocalSecretProfile, ProgramDoorProfile};
use aft::secret::call_context::SecretScopeGuard;
use aft::secret::{CallScopes, EligibilityForm, SecretScope};
use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::Arc;

fn helper(root: &Path, program: Program, reply: &'static [u8]) -> Listener {
    Listener::bind(
        root,
        program,
        Arc::new(|_, _| Ok(())),
        Arc::new(move |mut connection| Box::pin(async move { connection.send(reply).await })),
    )
    .unwrap()
}

fn door(level: SandboxMode, reference: &str, decision: Decision) -> Listener {
    let stamp = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": reference, "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    let scope = SecretScope::from_stamp(&stamp);
    let _scope = SecretScopeGuard::install(Some(Ok((
        CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        EligibilityForm::DirectHead,
    ))));
    EligibleDoor::for_call(level, false, false, false)
        .unwrap()
        .bind([("TERM".into(), "xterm".into())].into(), decision)
        .unwrap()
}

fn arm(door: &Listener, child: &std::process::Child) {
    let leader = ProcessIdentity::of_spawned(child, Program::Door).unwrap();
    // SAFETY: geteuid reads process metadata only.
    let uid = unsafe { libc::geteuid() };
    door.arm(CallSession::new(leader, uid, Program::Door).unwrap())
        .unwrap();
}

#[test]
fn native_program_door_control_record_matches_task_record_protection() {
    skip_if_landlock_absent!();
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let (mut fixture, outputs) = session_output_probe();
        let record = outputs.own.control_dir.join("door-start-0000000000000001");
        for path in [&outputs.own.json, &record] {
            fs::write(path, "original record").unwrap();
        }
        let mut profile: SandboxProfile =
            serde_json::from_reader(fs::File::open(fixture.profile.path()).unwrap()).unwrap();
        profile.mode = mode;
        profile
            .data_policy
            .write_allow
            .push(fixture.project.clone());
        fixture.profile = InheritedProfile::new(&profile);
        let writable = fixture.project.join("replacement");
        let script = format!(
            r#"probe() {{
                   if (printf modified > "$1") 2>/dev/null; then write=allowed; else write=denied; fi
                   printf replacement > {writable} || exit 3
                   if /bin/mv -f {writable} "$1" 2>/dev/null; then replace=allowed; else replace=denied; fi
                   printf '%s %s\n' "$write" "$replace"
               }}
               probe {metadata}
               probe {record}"#,
            writable = shell_path(&writable),
            metadata = shell_path(&outputs.own.json),
            record = shell_path(&record),
        );
        let output = fixture.launch_bash(&script);
        assert!(output.status.success(), "{mode:?}: {output:?}");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let results = stdout.lines().collect::<Vec<_>>();
        assert_eq!(results.len(), 2, "{mode:?}: {output:?}");
        assert_eq!(results[0], results[1], "{mode:?}: {output:?}");
        let final_contents = match results[0] {
            "denied denied" => "original record",
            "allowed denied" => "modified",
            "denied allowed" | "allowed allowed" => "replacement",
            _ => panic!("{mode:?}: unexpected write/replace results: {output:?}"),
        };
        if final_contents != "original record" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(cfg!(target_os = "linux") && mode == SandboxMode::Standard
                && stderr.contains("backend=landlock") && stderr.contains("unenforced=[")
                && profile.data_policy.deny.iter().any(|store| stderr.contains(&format!("write:{}", store.display()))),
                "the launcher allowed a task-store write without reporting the Standard Landlock limitation: {output:?}");
            eprintln!("Standard Landlock: task and door records both {stdout}");
        }
        for path in [&outputs.own.json, &record] {
            assert_eq!(fs::read_to_string(path).unwrap(), final_contents);
        }
    }
}

const CLIENT: &str = r#"
import array, base64, json, os, socket, struct, sys

def encoded(text):
    return base64.b64encode(text).decode('ascii')

def request(program='vercel', args=[b'deploy\nnow\tplease']):
    return dict(version=1, program=program, arguments=[encoded(arg) for arg in args],
        working_directory=encoded(os.getcwdb()), environment=[
            dict(state='value', name=encoded(b'TERM'), value=''),
            dict(state='set', name=encoded(b'VERCEL_TOKEN'))])

def send(conn, body, descriptors):
    data = json.dumps(body).encode('ascii')
    packet = struct.pack('!I', len(data)) + data
    assert conn.sendmsg([packet], [(socket.SOL_SOCKET, socket.SCM_RIGHTS,
        array.array('i', descriptors))]) == len(packet)

def reply(reader):
    header = reader.read(4)
    if not header:
        return None
    return json.loads(reader.read(struct.unpack('!I', header)[0]))

def connect(path):
    conn = socket.socket(socket.AF_UNIX)
    conn.settimeout(8)
    conn.connect(path)
    return conn
"#;

#[test]
fn native_program_door_coexists_with_both_kinds_of_ssh_agent() {
    skip_if_landlock_absent!();
    let root = tempfile::tempdir_in(aft::local_secret::helper::socket_parent()).unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let task_dir = root_path.join("task");
    fs::create_dir(&task_dir).unwrap();
    let upstream_path = task_dir.join("operator-agent.sock");
    let _upstream = UnixListener::bind(&upstream_path).unwrap();
    let script = format!(
        "{CLIENT}{}",
        r#"
def reach(path, expected):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(8)
        s.connect(path)
        if expected:
            assert s.recv(1) == expected.encode(), path
assert input() == 'armed'
with connect(sys.argv[1]) as conn, conn.makefile('rb') as reader:
    folder = os.open('.', os.O_RDONLY)
    send(conn, request(), [0, 1, 2, folder])
    os.close(folder)
    assert reply(reader) == {'type': 'received'}
    assert reply(reader) == {'type': 'run_inside'}
if len(sys.argv) > 2:
    reach(os.environ['SSH_AUTH_SOCK'], 'S')
else:
    reach(os.environ['SSH_AUTH_SOCK'], None)
print('both sockets reached')
"#
    );
    let mounts: &[bool] = if cfg!(target_os = "linux") {
        &[false, true]
    } else {
        &[false]
    };
    for &mounts in mounts {
        for with_helper in [false, true] {
            let expected_folder = fs::metadata(&task_dir).unwrap();
            let door = door(
                SandboxMode::Standard,
                "native-probe",
                Arc::new(move |start, mut connection| {
                    use std::os::unix::fs::MetadataExt;
                    let expected = (expected_folder.dev(), expected_folder.ino());
                    Box::pin(async move {
                        assert_eq!(start.request.program(), "vercel");
                        assert_eq!(
                            start.request.arguments().collect::<Vec<_>>(),
                            [OsStr::new("deploy\nnow\tplease")]
                        );
                        assert_eq!(
                            start.environment.get(OsStr::new("TERM")),
                            Some(&Some("".into()))
                        );
                        assert_eq!(
                            start.environment.get(OsStr::new("VERCEL_TOKEN")),
                            Some(&None)
                        );
                        let fds = start.descriptors;
                        for fd in [&fds.stdin, &fds.stdout, &fds.stderr, &fds.working_directory] {
                            // SAFETY: `fd` is an owned, open descriptor.
                            assert_ne!(
                                unsafe { libc::fcntl(fd.as_fd().as_raw_fd(), libc::F_GETFD) }
                                    & libc::FD_CLOEXEC,
                                0
                            );
                        }
                        let folder = fs::File::from(fds.working_directory).metadata().unwrap();
                        assert_eq!((folder.dev(), folder.ino()), expected);
                        fs::File::from(fds.stdout)
                            .write_all(b"door stdout\n")
                            .unwrap();
                        fs::File::from(fds.stderr)
                            .write_all(b"door stderr\n")
                            .unwrap();
                        door_protocol::send_reply(&mut connection, &Reply::RunInside).await
                    })
                }),
            );
            let ssh = with_helper.then(|| helper(&root_path, Program::Ssh, b"S"));
            let mut profile = report_test_profile(&task_dir, SandboxMode::Standard);
            profile.program_door = Some(ProgramDoorProfile {
                socket: door.endpoint().to_owned(),
                announced_channel: None,
            });
            if let Some(ssh) = &ssh {
                profile.local_secret = Some(LocalSecretProfile {
                    helper_socket: Some(ssh.endpoint().to_owned()),
                    ..Default::default()
                });
                profile.socket_deny.push(upstream_path.clone());
            } else {
                profile.loopback_tcp_connect_deny = vec![45999];
            }
            if mounts {
                profile.linux_mounts = Some(Default::default());
            }
            // A piped AFT launch keeps its shell supervisor as session leader.
            // The Linux launcher blocks process inspection while serving
            // connections, which changes the owner of its /proc entry to root.
            let mut child = Command::new("/bin/sh");
            child
                .args(["-c", "\"$@\"; code=$?; exit \"$code\"", "aft-door-probe"])
                .arg(aft_binary::source_binary());
            #[cfg(target_os = "linux")]
            let _channel = {
                let listeners: Vec<_> = ssh.iter().chain([&door]).collect();
                let channel = Listener::announced_channel_for_test(&listeners).unwrap();
                let fd = channel.as_raw_fd();
                profile.program_door.as_mut().unwrap().announced_channel = Some(fd);
                // SAFETY: fcntl only clears CLOEXEC in the child, where the
                // native launcher takes ownership of this descriptor.
                unsafe {
                    child.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                channel
            };
            // SAFETY: setsid changes only the child's session and is fork-safe.
            unsafe {
                child.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            child
                .args(["sandbox-launch", "--profile-json"])
                .arg(serde_json::to_string(&profile).unwrap())
                .args(["--", "/usr/bin/python3", "-I", "-B", "-c", &script])
                .arg(door.endpoint())
                .env(
                    "SSH_AUTH_SOCK",
                    ssh.as_ref()
                        .map_or(upstream_path.as_path(), Listener::endpoint),
                )
                .current_dir(&task_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if with_helper {
                child.arg("managed");
            }
            let mut child = child.spawn().unwrap();
            #[cfg(target_os = "linux")]
            drop(_channel);
            arm(&door, &child);
            if let Some(ssh) = &ssh {
                let leader = ProcessIdentity::of_spawned(&child, Program::Ssh).unwrap();
                // SAFETY: geteuid reads process metadata only.
                let uid = unsafe { libc::geteuid() };
                ssh.arm(CallSession::new(leader, uid, Program::Ssh).unwrap())
                    .unwrap();
            }
            let written = child.stdin.take().unwrap().write_all(b"armed\n");
            let output = child.wait_with_output().unwrap();
            let report = String::from_utf8_lossy(&output.stderr);
            eprintln!("mounts={mounts} with_helper={with_helper}: {report}");
            #[cfg(target_os = "linux")]
            if mounts && std::env::var_os("AFT_TEST_REQUIRE_BWRAP").is_some() {
                assert!(
                    report.contains(" backend=bwrap "),
                    "the door probe requires active bubblewrap: {report}"
                );
            }
            written.unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"door stdout\nboth sockets reached\n");
            assert!(report.contains("door stderr\n"));
        }
    }
}

fn client(script: &str) -> Command {
    let script = format!("{CLIENT}{script}");
    let mut command = Command::new("/usr/bin/python3");
    command
        .args(["-I", "-B", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid changes only the child's session and is fork-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command
}

fn release(child: &mut std::process::Child, command: &[u8]) {
    child.stdin.take().unwrap().write_all(command).unwrap();
}

#[test]
fn native_program_door_rejects_another_heads_session_and_a_detached_child() {
    let decision: Decision = Arc::new(|_, mut connection| {
        Box::pin(async move { door_protocol::send_reply(&mut connection, &Reply::RunInside).await })
    });
    let first = door(SandboxMode::Standard, "first-head", decision.clone());
    let second = door(SandboxMode::Standard, "second-head", decision);
    let fixture = r#"
assert input() == 'armed'

def refused(path):
    with connect(path) as conn:
        # A caller from another session is rejected before the request read,
        # not when the admitted reader's deadline expires.
        conn.settimeout(2)
        assert conn.recv(1) == b''

with connect(os.environ['OWN_DOOR']) as conn, conn.makefile('rb') as reader:
    folder = os.open('.', os.O_RDONLY)
    send(conn, request(), [0, 1, 2, folder])
    os.close(folder)
    assert reply(reader)['type'] == 'received'
    assert reply(reader)['type'] == 'run_inside'
refused(os.environ['OTHER_DOOR'])
pid = os.fork()
if pid == 0:
    os.setsid()
    refused(os.environ['OWN_DOOR'])
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
"#;
    let mut first_child = client("assert input() == 'stop'\n").spawn().unwrap();
    arm(&first, &first_child);
    let mut second_child = client(fixture)
        .env("OWN_DOOR", second.endpoint())
        .env("OTHER_DOOR", first.endpoint())
        .spawn()
        .unwrap();
    arm(&second, &second_child);
    release(&mut second_child, b"armed\n");
    let result = second_child.wait_with_output().unwrap();
    release(&mut first_child, b"stop\n");
    assert!(first_child.wait_with_output().unwrap().status.success());
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn native_program_door_bounds_frames_and_acknowledges_before_deciding() {
    let decision: Decision = Arc::new(|start, mut connection| {
        Box::pin(async move {
            // The waiting client sends this byte only after seeing Received.
            let mut resume = [0];
            connection.read_exact(&mut resume).await?;
            assert_eq!(resume, *b"!");
            assert_eq!(start.request.program(), "sudo");
            door_protocol::send_reply(&mut connection, &Reply::RunInside).await
        })
    });
    let door = door(SandboxMode::Off, "open-head", decision);
    let fixture = r#"
assert input() == 'armed'
folder = os.open('.', os.O_RDONLY)
fds = [0, 1, 2, folder]

def sudo(args=[b'deploy']):
    # At the level Open, the caller says whether sudo needs a password.
    return dict(request('sudo', args), open_sudo='needed')

def bad(body, count=4):
    with connect(sys.argv[1]) as conn, conn.makefile('rb') as reader:
        # A separate socket lets the caller check that every received copy of
        # the supplied descriptor was closed, including surplus copies.
        peer, victim = socket.socketpair()
        with peer, victim:
            peer.settimeout(2)
            send(conn, body, [victim.fileno()] * count)
            victim.close()
            try:
                assert reply(reader) == {'type': 'refused', 'reason': {'type': 'protocol'}}
            except ConnectionResetError:
                # If the header was invalid the server need not drain the body.
                assert count != 4
            assert peer.recv(1) == b''

bad(dict(sudo(), version=2))
bad(dict(sudo(), unexpected=True))
extra = sudo()
extra['environment'][0]['unexpected'] = True
bad(extra)
bad(sudo(), 3)
bad(sudo(), 5)
bad(sudo(), 40)
bad(request('sudo'))
bad(request('vercel'))

with connect(sys.argv[1]) as conn, conn.makefile('rb') as reader:
    header = struct.pack('!I', 256 * 1024 - 4 + 1)
    conn.sendmsg([header[:1]], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', fds))])
    conn.sendall(header[1:])
    assert reply(reader) == {'type': 'refused', 'reason': {'type': 'too_long'}}

with connect(sys.argv[1]) as half, half.makefile('rb') as half_reader:
    half.sendmsg([b'\0'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', fds))])
    with connect(sys.argv[1]) as conn, conn.makefile('rb') as reader:
        send(conn, sudo([b'\xff']), fds)
        assert reply(reader)['type'] == 'received'
        assert reply(reader)['reason']['line'] == "`sudo` didn't start: its arguments hold characters that can't be shown to the person."

    for length in [1995, 1996]:
        with connect(sys.argv[1]) as conn, conn.makefile('rb') as reader:
            send(conn, sudo([b'x' * length]), fds)
            assert reply(reader)['type'] == 'received'
            if length == 1995:
                conn.sendall(b'!')
                assert reply(reader)['type'] == 'run_inside'
            else:
                assert reply(reader) == {'type': 'refused', 'reason': {'type': 'too_long'}}
    assert reply(half_reader) == {'type': 'refused', 'reason': {'type': 'protocol'}}
os.close(folder)
"#;
    let mut child = client(fixture).arg(door.endpoint()).spawn().unwrap();
    arm(&door, &child);
    release(&mut child, b"armed\n");
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(target_os = "linux")]
pub(super) fn measure_inside_round_trip_and_waiting_memory() {
    fn anonymous_kib() -> i64 {
        let report = fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        report
            .lines()
            .find_map(|line| {
                line.strip_prefix("Anonymous:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap()
    }
    let decision: Decision = Arc::new(|start, mut connection| {
        Box::pin(async move {
            if start.request.arguments().next() == Some(OsStr::new("hold")) {
                // Confirm the handler itself is resident before the memory sample.
                connection.send(b"w").await?;
                let mut release = [0];
                connection.read_exact(&mut release).await?;
            }
            door_protocol::send_reply(&mut connection, &Reply::RunInside).await
        })
    });
    let door = door(SandboxMode::Standard, "network-measurement", decision);
    let script = r#"
import statistics, time
assert input() == 'armed'
folder = os.open('.', os.O_RDONLY)
fds = [0, 1, 2, folder]

def begin(args):
    conn = connect(sys.argv[1])
    reader = conn.makefile('rb')
    send(conn, request('vercel', args), fds)
    assert reply(reader)['type'] == 'received'
    return conn, reader

times = []
for _ in range(120):
    since = time.perf_counter_ns()
    conn, reader = begin([])
    with conn, reader:
        assert reply(reader)['type'] == 'run_inside'
    times.append(time.perf_counter_ns() - since)
print(f'RunInside round trip (100 warm requests): {statistics.median(times[20:]) / 1000:.1f} µs median', flush=True)
assert input() == 'hold'
waiting = []
for _ in range(16):
    conn, reader = begin([b'hold'])
    assert reader.read(1) == b'w'
    waiting.append((conn, reader))
print('waiting', flush=True)
assert input() == 'release'
for conn, reader in waiting:
    with conn, reader:
        conn.sendall(b'!')
        assert reply(reader)['type'] == 'run_inside'
os.close(folder)
"#;
    let mut child = client(script).arg(door.endpoint()).spawn().unwrap();
    arm(&door, &child);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    input.write_all(b"armed\n").unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert!(line.starts_with("RunInside round trip"), "{line:?}");
    eprint!("{line}");
    let baseline = anonymous_kib();
    input.write_all(b"hold\n").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "waiting");
    let delta = anonymous_kib() - baseline;
    eprintln!("16 waiting handlers: {delta} KiB daemon anonymous RSS delta ({:.1} KiB per waiting request; includes allocator overhead)", delta as f64 / 16.0);
    input.write_all(b"release\n").unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
}

use super::*;
use aft::config::SandboxMode;
use aft::local_secret::caller::{CallSession, ProcessIdentity};
use aft::local_secret::helper::Listener;
use aft::local_secret::refusal::Program;
use aft::sandbox_profile::{LocalSecretProfile, ProgramDoorProfile};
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

#[test]
fn native_program_door_coexists_with_both_kinds_of_ssh_agent() {
    skip_if_landlock_absent!();
    let root = tempfile::tempdir_in(aft::local_secret::helper::socket_parent()).unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let task_dir = root_path.join("task");
    fs::create_dir(&task_dir).unwrap();
    let upstream_path = task_dir.join("operator-agent.sock");
    let _upstream = UnixListener::bind(&upstream_path).unwrap();
    let script = r#"
import os, socket, sys
def reach(path, expected):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(8)
        s.connect(path)
        if expected:
            assert s.recv(1) == expected.encode(), path
assert input() == 'armed'
reach(sys.argv[1], 'D')
if len(sys.argv) > 2:
    reach(os.environ['SSH_AUTH_SOCK'], 'S')
else:
    reach(os.environ['SSH_AUTH_SOCK'], None)
print('both sockets reached')
"#;
    let mounts: &[bool] = if cfg!(target_os = "linux") {
        &[false, true]
    } else {
        &[false]
    };
    for &mounts in mounts {
        for with_helper in [false, true] {
            let door = helper(&root_path, Program::Git, b"D");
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
                .args(["--", "/usr/bin/python3", "-I", "-B", "-c", script])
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
            let leader = ProcessIdentity::of_spawned(&child, Program::Git).unwrap();
            // SAFETY: geteuid reads process metadata only.
            let uid = unsafe { libc::geteuid() };
            door.arm(CallSession::new(leader, uid, Program::Git).unwrap())
                .unwrap();
            if let Some(ssh) = &ssh {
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
            assert_eq!(output.stdout, b"both sockets reached\n");
        }
    }
}

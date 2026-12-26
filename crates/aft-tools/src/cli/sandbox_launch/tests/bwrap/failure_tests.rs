//! Launcher failure, fallback and supervision tests. The fallback tests run
//! AFT's real launcher on whichever bubblewrap failure the host produces
//! (missing, or user namespaces refused); the direct Landlock launch that
//! follows is the same for both causes, and AFT's report lines for each cause
//! are pinned against synthetic events in `native_hooks_tests.rs`.

use super::super::{run as run_launcher, SANDBOX_UNAVAILABLE_EXIT_CODE};
use super::*;
use std::ffi::OsString;
use std::os::fd::{IntoRawFd, RawFd};
use std::os::unix::process::CommandExt;

const UNAVAILABLE: &str = "sandbox_unavailable";
const CHILD: &str = "AFT_BWRAP_FAILURE_TEST_CHILD";
/// The two ways in which bubblewrap says that it may not work here. Ubuntu and Debian
/// ship the second one.
const NO_USERNS: [&str; 2] = [
    "bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.",
    "bwrap: No permissions to create new namespace, likely because the kernel does not allow non-privileged user namespaces.",
];

/// The fallback cause this host produces, or `None` when bubblewrap works
/// here and launches never take the direct Landlock fallback.
fn host_fallback_cause() -> Option<&'static str> {
    let bwrap = Path::new("/usr/bin/bwrap");
    if !bwrap.exists() {
        return Some("bwrap_missing");
    }
    let output = Command::new(bwrap)
        .args([
            "--unshare-user",
            "--disable-userns",
            "--dev-bind",
            "/",
            "/",
            "--",
            "/usr/bin/true",
        ])
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    if output.status.code() == Some(1)
        && NO_USERNS
            .iter()
            .any(|text| output.stderr.starts_with(text.as_bytes()))
    {
        return Some("bwrap_user_namespace_unavailable");
    }
    eprintln!("skipped direct Landlock fallback test: bubblewrap works on this host");
    None
}

/// Whether the launcher that `command` starts has a list of local sockets. With `refused`
/// it runs as in a container that forbids what the list needs, and has none.
fn has_socket_list(command: &mut Command, refused: bool) -> bool {
    if refused {
        // SAFETY: the closure makes only system calls, with data of its own.
        unsafe {
            command.pre_exec(|| {
                let step = |code: u32, jf, k| libc::sock_filter {
                    code: code as u16,
                    jt: 0,
                    jf,
                    k,
                };
                let answer = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
                let call = libc::SYS_pidfd_getfd as u32;
                let mut filter = [
                    step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
                    step(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 1, call),
                    step(libc::BPF_RET | libc::BPF_K, 0, answer),
                    step(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW),
                ];
                let program = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_mut_ptr(),
                };
                let one: libc::c_ulong = 1;
                let mode = libc::SECCOMP_MODE_FILTER as libc::c_ulong;
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, one, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_SECCOMP, mode, &program) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        };
    }
    // This computer can have such a filter itself.
    !refused && aft::sandbox_spawn::native_profile::service_calls::refused_call().is_none()
}

#[test]
#[ignore = "subprocess for tests that install confinement or exec a payload"]
fn bwrap_failures_child() {
    let stage = std::env::var(CHILD).unwrap();
    let profile: SandboxProfile = serde_json::from_str(&std::env::var("PROFILE").unwrap()).unwrap();
    let payload = serde_json::from_str::<Vec<String>>(&std::env::var("PAYLOAD").unwrap())
        .unwrap()
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    let marker = PathBuf::from(std::env::var_os("MARKER").unwrap());
    let result = match stage.as_str() {
        // AFT's real launcher, in this process.
        "fallback" => {
            let mut args: Vec<OsString> = vec![
                "--profile-json".into(),
                serde_json::to_string(&profile).unwrap().into(),
                "--failure-marker".into(),
                marker.into(),
                "--failure-fd".into(),
                "4".into(),
                "--".into(),
            ];
            args.extend(payload);
            run_launcher(args)
        }
        // The launcher as bubblewrap re-enters it, given the shared launch
        // envelope the outer launcher writes. Descriptor 4 is its setup channel.
        "inner" => {
            let mut shared = native_profile(&profile, NativeBackend::Linux).unwrap();
            // A mount-only canary as the outer launcher would declare it.
            if let Some(path) = std::env::var_os("DENIED_WHEN_MOUNTS_APPLY") {
                shared.denied_when_mounts_apply.push(PathBuf::from(path));
            }
            let envelope = serde_json::json!({
                "profile": shared,
                "unenforced": [],
                "signals": {"ignore_int": false, "ignore_quit": false},
            });
            let path = marker.with_extension("envelope");
            fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
            let fd = File::open(&path).unwrap().into_raw_fd();
            let mut args: Vec<OsString> = vec![
                "--bwrap-inner".into(),
                "--profile-fd".into(),
                fd.to_string().into(),
                "--setup-fd".into(),
                "4".into(),
                "--".into(),
            ];
            args.extend(payload);
            run_launcher(args)
        }
        "remote" => {
            let mut args = vec![
                "--remote-strict".into(),
                "--profile-json".into(),
                serde_json::to_string(&profile).unwrap().into(),
                "--failure-fd".into(),
                "3".into(),
                "--".into(),
            ];
            args.extend(payload);
            run_launcher(args)
        }
        _ => panic!("unknown subprocess stage {stage}"),
    };
    match result {
        Ok(()) => panic!("test subprocess returned without executing or refusing payload"),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(error.exit_code());
        }
    }
}

fn child_test() -> Command {
    let (_, test_path) = concat!(module_path!(), "::bwrap_failures_child")
        .split_once("::")
        .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test_path, "--ignored", "--nocapture"]);
    command
}

fn child(stage: &str, profile: &SandboxProfile, marker: &Path, payload: &[&str]) -> Command {
    let mut command = child_test();
    command
        .env(CHILD, stage)
        .env("PROFILE", serde_json::to_string(profile).unwrap())
        .env("PAYLOAD", serde_json::to_string(payload).unwrap())
        .env("MARKER", marker);
    command
}

fn install_marker(command: &mut Command, marker: &Path, fd: RawFd) {
    let file = File::create(marker).unwrap();
    let source = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
    assert!(source >= 5);
    let source = unsafe { File::from_raw_fd(source) };
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(source.as_raw_fd(), fd) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn expect_refusal(output: Output, marker: &Path, fd_contents: &Path, detail: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(SANDBOX_UNAVAILABLE_EXIT_CODE),
        "{stderr}"
    );
    assert!(
        stderr.contains(UNAVAILABLE) && stderr.contains(detail),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), UNAVAILABLE);
    assert_eq!(fs::read_to_string(fd_contents).unwrap(), UNAVAILABLE);
}

const CHECK_FD_AND_EXIT: &str = r#"
import errno, fcntl, sys
from pathlib import Path
fd, sentinel, code = sys.argv[1:]
try:
    fcntl.fcntl(int(fd), fcntl.F_GETFD)
except OSError as e:
    assert e.errno == errno.EBADF, e
else:
    raise AssertionError('setup descriptor reached the payload')
with Path(sentinel).open('a') as f:
    f.write('started\n')
sys.exit(int(code))
"#;

fn fd_payload<'a>(fd: &'a str, sentinel: &'a Path, code: &'a str) -> [&'a str; 8] {
    [
        "/usr/bin/python3",
        "-I",
        "-B",
        "-c",
        CHECK_FD_AND_EXIT,
        fd,
        sentinel.to_str().unwrap(),
        code,
    ]
}

#[test]
fn bwrap_failures_only_trusted_path_absence_and_explicit_userns_refusal_fall_back() {
    // The shared launcher classifies the bubblewrap probe; AFT reports the
    // cause it selected. Here the real launcher falls back on the host's own
    // cause, and any other probe failure is a refusal (pinned in
    // native_hooks_tests.rs).
    let Some(token) = host_fallback_cause() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut profile = fixture(root, SandboxMode::Credentials);
    profile.linux_mounts = Some(LinuxMountPolicy::default());
    let marker = root.join("marker");
    let fd_contents = root.join("fd");
    let sentinel = root.join("started");
    let mut cmd = child(
        "fallback",
        &profile,
        &marker,
        &fd_payload("4", &sentinel, "0"),
    );
    install_marker(&mut cmd, &fd_contents, 4);
    let stderr = passed(cmd.output().unwrap());
    assert!(
        stderr.contains(&format!(
            "sandbox-launch: profile=credentials unenforced=[{token}] (bubblewrap unavailable; using direct Landlock)"
        )),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "started\n");
    assert!(!marker.exists());
    assert_eq!(fs::read(&fd_contents).unwrap(), b"");
}

#[test]
fn bwrap_failures_permissive_fallback_enforces_read_denies_but_keeps_broad_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let Some(token) = host_fallback_cause() else {
        return;
    };
    let credential = root.join("home/cred");
    let read_mask = root.join("other/read");
    let read_only = root.join("other/write");
    let startup_controls = home_startup_controls(&root.join("home"));
    let deferred = root.join("checkout");
    let cargo = root.join("home/cargo");
    let private = root.join("private/db");
    let socket = root.join("home/ssh.sock");
    for path in [&credential, &read_mask, &read_only, &private] {
        seed(path);
    }
    fs::create_dir(&cargo).unwrap();
    for mode in [SandboxMode::Credentials, SandboxMode::Standard] {
        for refused in [false, true] {
            let mut profile = fixture(root, mode);
            profile.worker_jail = true;
            let mut mounts = LinuxMountPolicy {
                credential_masks: vec![credential.clone()],
                cargo_homes: vec![cargo.clone()],
                ..Default::default()
            };
            let mut expected = vec![
                token.into(),
                format!("mask:{}*", cargo.join("credentials").display()),
                format!("operator gh fence: unenforced ({mode} profile)"),
            ];
            if mode == SandboxMode::Standard {
                mounts.read_masks.push(read_mask.clone());
                mounts.read_only.push(read_only.clone());
                mounts.read_only.extend(startup_controls.iter().cloned());
                mounts.deferred_read_only.push(deferred.clone());
                profile.data_policy.deny.push(private.clone());
                profile.socket_deny.push(socket.clone());
                profile.worker_gh_fence = Some(WorkerGhFence::Canary {
                    paths: vec![credential.clone()],
                });
                expected.extend([
                    format!("mask:{}", read_mask.display()),
                    format!("mask:{}", private.display()),
                    format!("read_only_bind:{}", read_only.display()),
                    format!("read_only_bind:{}", deferred.display()),
                    format!("socket_deny:{}", socket.display()),
                ]);
                expected.extend(
                    startup_controls
                        .iter()
                        .map(|path| format!("read_only_bind:{}", path.display())),
                );
            } else {
                profile.worker_gh_fence = Some(WorkerGhFence::Unenforced);
            }
            profile.linux_mounts = Some(mounts);
            let sentinel = root.join(format!("started-{mode}-{refused}-{token}"));
            let marker = sentinel.with_extension("marker");
            let fd_contents = sentinel.with_extension("fd");
            let script = format!(
                "{}\n{}",
                r#"
from pathlib import Path
import errno, os, sys
credential, broad, parent = sys.argv[-3:]
try:
    Path(credential).read_text()
except PermissionError as error:
    assert error.errno == errno.EACCES, error
else:
    raise AssertionError('credential is readable')
Path(broad).write_text('broad write allowed')
try:
    os.kill(int(parent), 0)
except OSError as error:
    assert error.errno == errno.EPERM, error
    print('outside_signal=denied', flush=True)
else:
    print('outside_signal=allowed', flush=True)
del sys.argv[-3:]
"#,
                CHECK_FD_AND_EXIT
            );
            let parent = std::process::id().to_string();
            let payload = [
                "/usr/bin/python3",
                "-I",
                "-B",
                "-c",
                &script,
                "4",
                sentinel.to_str().unwrap(),
                "78",
                credential.to_str().unwrap(),
                read_only.to_str().unwrap(),
                parent.as_str(),
            ];
            let mut cmd = child("fallback", &profile, &marker, &payload);
            install_marker(&mut cmd, &fd_contents, 4);
            let listed = has_socket_list(&mut cmd, refused);
            let output = cmd.output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(78), "{stderr}");
            assert_eq!(fs::read_to_string(&sentinel).unwrap(), "started\n");
            assert_eq!(
                fs::read_to_string(&read_only).unwrap(),
                "broad write allowed"
            );
            assert!(!marker.exists(), "{stderr}");
            assert_eq!(fs::read(&fd_contents).unwrap(), b"");
            assert!(
                stderr.contains(&format!("sandbox-launch: profile={mode} unenforced=[")),
                "{stderr}"
            );
            assert!(!stderr.contains(UNAVAILABLE), "{stderr}");
            for kind in ["mask", "read"] {
                assert!(
                    !stderr.contains(&format!("{kind}:{}", credential.display())),
                    "{stderr}"
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let signal = stdout
                .lines()
                .find(|line| line.starts_with("outside_signal="));
            super::roles_tests::assert_signal_report(
                &stderr,
                signal.expect("targeted signal probe"),
            );
            for block in expected {
                assert!(stderr.contains(&block), "missing {block} in {stderr}");
            }
            // Only the list keeps a command from the session's services.
            for open in [
                "app_launch",
                "session_dbus_keyring",
                "local_sockets=unavailable",
            ] {
                assert_eq!(stderr.contains(open), !listed, "{open}: {stderr}");
            }
        }
    }
}

#[test]
fn bwrap_failures_missing_bwrap_landlock_enforces_credential_and_configured_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let Some(token) = host_fallback_cause() else {
        return;
    };
    let home = root.join("home");
    let ssh = home.join(".ssh");
    let key = ssh.join("id_probe");
    let project_file = root.join("checkout/project-file");
    let denied = root.join("checkout/denied-file");
    let unrelated = home.join("notes");
    let new_file = home.join("new-notes");
    for path in [&key, &project_file, &denied, &unrelated] {
        seed(path);
    }
    let script = r#"
from pathlib import Path
import errno, sys

project, ordinary, denied, key, new = map(Path, sys.argv[1:])
assert project.read_text() == 's5-disposable-secret'
assert ordinary.read_text() == 's5-disposable-secret'
assert key in key.parent.iterdir(), 'Landlock should still allow directory listings'
new.write_text('writes remain allowed')
for path in (denied, key, new):
    try:
        path.read_text()
    except PermissionError as error:
        assert error.errno == errno.EACCES, error
    else:
        raise AssertionError(f'{path} is readable')
"#;
    let cases = [SandboxMode::Credentials, SandboxMode::Standard]
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)]);
    for (mode, refused) in cases {
        let mut profile = fixture(root, mode);
        // The profile carries exact read denies for built-in credential paths.
        profile.read_deny = vec![ssh.clone()];
        if mode == SandboxMode::Credentials {
            profile.read_deny.push(denied.clone());
        }
        // Standard carries configured read denies in the mount policy.
        profile.linux_mounts = Some(LinuxMountPolicy {
            credential_masks: vec![denied.clone(), ssh.clone()],
            ..Default::default()
        });
        let marker = root.join("failure-marker");
        let fd_contents = root.join("fd-contents");
        let payload = [
            "/usr/bin/python3",
            "-I",
            "-B",
            "-c",
            script,
            project_file.to_str().unwrap(),
            unrelated.to_str().unwrap(),
            denied.to_str().unwrap(),
            key.to_str().unwrap(),
            new_file.to_str().unwrap(),
        ];
        let mut cmd = child("fallback", &profile, &marker, &payload);
        install_marker(&mut cmd, &fd_contents, 4);
        let listed = has_socket_list(&mut cmd, refused);
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert!(stderr.contains(token), "{stderr}");
        // Only the list keeps a command from the session's services.
        let open = if listed { "" } else { "app_launch" };
        let report = format!("sandbox-launch: profile={mode} backend=landlock unenforced=[{open}]");
        assert!(stderr.lines().any(|line| line == report), "{stderr}");
        for path in [&denied, &ssh] {
            assert!(!stderr.contains(path.to_str().unwrap()), "{stderr}");
        }
        fs::remove_file(&new_file).unwrap();
    }
}

#[test]
fn bwrap_failures_strict_fallback_enforces_allowlist_and_refuses_mandatory_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let Some(token) = host_fallback_cause() else {
        return;
    };
    let outside = root.join("outside");
    seed(&outside);
    let checkout = root.join("checkout");
    let nested = checkout.join("mandatory");
    let startup_controls = home_startup_controls(&root.join("home"));
    seed(&nested);
    let mut profile = fixture(root, SandboxMode::Strict);
    profile.read_allow = ["/usr", "/lib", "/lib64"]
        .map(PathBuf::from)
        .into_iter()
        .filter(|p| p.exists())
        .chain([checkout])
        .collect();
    {
        profile.linux_mounts = Some(LinuxMountPolicy {
            credential_masks: vec![outside.clone()],
            read_only: startup_controls.to_vec(),
            fallback_write_deny: vec![outside.clone()],
            ..Default::default()
        });
        let sentinel = profile.temp_dir.join(token);
        let marker = root.join(format!("{token}.marker"));
        let fd_contents = root.join(format!("{token}.fd"));
        let script = format!(
            "{}\n{}",
            r#"
from pathlib import Path
import sys
outside = Path(sys.argv.pop())
for try_access in [lambda: outside.read_bytes(), lambda: outside.write_bytes(b'new')]:
    try:
        try_access()
    except PermissionError:
        pass
    else:
        raise AssertionError('Strict fallback granted access outside its allowlist')
"#,
            CHECK_FD_AND_EXIT
        );
        let payload = [
            "/usr/bin/python3",
            "-I",
            "-B",
            "-c",
            &script,
            "4",
            sentinel.to_str().unwrap(),
            "0",
            outside.to_str().unwrap(),
        ];
        let run = |profile: &SandboxProfile| {
            let mut cmd = child("fallback", profile, &marker, &payload);
            install_marker(&mut cmd, &fd_contents, 4);
            cmd.output().unwrap()
        };
        let stderr = passed(run(&profile));
        assert!(
            stderr.contains(token) && stderr.contains(&format!("mask:{}", outside.display())),
            "{stderr}"
        );
        for path in &startup_controls {
            let expected = format!("read_only_bind:{}", path.display());
            assert!(stderr.contains(&expected), "missing {expected} in {stderr}");
        }
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "started\n");
        assert!(!marker.exists());
        assert_eq!(fs::read(&fd_contents).unwrap(), b"");
        fs::remove_file(&sentinel).unwrap();
        profile
            .linux_mounts
            .as_mut()
            .unwrap()
            .fallback_write_deny
            .push(nested.clone());
        expect_refusal(
            run(&profile),
            &marker,
            &fd_contents,
            "overlaps mandatory deny",
        );
        assert!(!sentinel.exists());
    }
    assert_eq!(fs::read_to_string(outside).unwrap(), SEED);
}

#[test]
fn bwrap_failures_strict_fallback_protects_exact_project_control_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let Some(token) = host_fallback_cause() else {
        return;
    };
    let mut profile = fixture(&root, SandboxMode::Strict);
    profile.worker_jail = true;
    let target = root.join("outside/config.json");
    let plain = root.join("outside/plain.json");
    seed(&target);
    seed(&plain);
    let checkout = &profile.writable_roots[0];
    let link = checkout.join(".mcp.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let nested = checkout.join(".vscode");
    fs::create_dir(&nested).unwrap();
    profile.writable_files = vec![target.clone(), plain.clone()];
    profile.write_deny_nested = vec![link.clone(), target.clone(), nested.clone()];
    profile.linux_mounts = Some(LinuxMountPolicy {
        read_only: vec![link.clone(), target.clone(), nested.clone()],
        ..Default::default()
    });

    let script = r#"
from pathlib import Path
import sys
target, plain = map(Path, sys.argv[1:])
plain.write_text('allowed')
try:
    target.write_text('not allowed')
except PermissionError:
    pass
else:
    raise AssertionError('Strict fallback granted write access to the project control target')
"#;
    let payload = [
        "/usr/bin/python3",
        "-I",
        "-B",
        "-c",
        script,
        target.to_str().unwrap(),
        plain.to_str().unwrap(),
    ];
    let mut cmd = child("fallback", &profile, &root.join("marker"), &payload);
    install_marker(&mut cmd, &root.join("fd"), 4);
    let stderr = passed(cmd.output().unwrap());
    assert_eq!(fs::read_to_string(&target).unwrap(), SEED);
    assert_eq!(fs::read_to_string(&plain).unwrap(), "allowed");
    assert!(stderr.contains(token), "{stderr}");
    assert!(
        stderr.contains(&format!("read_only_bind:{}", link.display())),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("read_only_bind:{}", nested.display())),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("read_only_bind:{}", target.display())),
        "{stderr}"
    );
}

#[test]
fn bwrap_failures_inner_failure_and_payload_exit_78_have_distinct_markers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut profile = fixture(root, SandboxMode::Strict);
    let denied = root.join("checkout/mandatory");
    seed(&denied);
    profile.write_deny.push(denied);
    let marker = root.join("marker");
    let fd_contents = root.join("fd");
    let sentinel = root.join("started");
    let payload = fd_payload("4", &sentinel, "78");
    let run = |profile: &SandboxProfile| {
        let mut cmd = child("inner", profile, &marker, &payload);
        install_marker(&mut cmd, &fd_contents, 4);
        cmd.output().unwrap()
    };
    let output = run(&profile);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(78), "{stderr}");
    assert!(
        stderr.contains("sandbox_unavailable: failed to apply Landlock ruleset: ")
            && stderr.contains("overlaps mandatory deny"),
        "{stderr}"
    );
    // The outer launcher writes AFT's marker once it sees this refusal on
    // the setup channel; the re-entered launcher only signals it.
    assert!(!marker.exists());
    assert_eq!(fs::read(&fd_contents).unwrap(), b"F");
    assert!(!sentinel.exists());
    profile.mode = SandboxMode::Credentials;
    let output = run(&profile);
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    assert!(!marker.exists());
    // The payload checked that the setup descriptor (4) closed on exec.
    assert_eq!(fs::read(&fd_contents).unwrap(), b"C");
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "started\n");
}

/// Inside bubblewrap the mount-only canary must be denied once the mounts
/// apply; a readable one is refused by AFT's own check, before the payload.
#[test]
fn bwrap_failures_inner_refuses_a_readable_mount_only_canary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = fixture(root, SandboxMode::Credentials);
    let canary = root.join("jail/canary");
    seed(&canary);
    let marker = root.join("marker");
    let fd_contents = root.join("fd");
    let sentinel = root.join("started");
    let mut cmd = child("inner", &profile, &marker, &fd_payload("4", &sentinel, "0"));
    cmd.env("DENIED_WHEN_MOUNTS_APPLY", &canary);
    install_marker(&mut cmd, &fd_contents, 4);
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(SANDBOX_UNAVAILABLE_EXIT_CODE),
        "{stderr}"
    );
    assert!(
        stderr.lines().any(|line| line
            == format!(
                "sandbox_unavailable: the worker jail does not deny its gh-shim canary {} (Readable); refusing to start an unfenced worker shell",
                canary.display()
            )),
        "{stderr}"
    );
    assert_eq!(fs::read(&fd_contents).unwrap(), b"F");
    assert!(!sentinel.exists());
}

/// AFT's own preparation runs once bubblewrap is chosen and before the mount
/// snapshot; its refusals reach the caller with AFT's wording and marker.
#[test]
fn bwrap_failures_live_before_bubblewrap_refuses_with_aft_wording() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sentinel = root.join("started");

    // A Credentials worker always carries an unenforced gh fence; without it
    // the re-entered launcher would print a wrong mount line.
    let mut uncarried = fixture(root, SandboxMode::Credentials);
    uncarried.worker_jail = true;
    uncarried.linux_mounts = Some(LinuxMountPolicy::default());

    // A worker may restore only its own GitHub read broker endpoint.
    let mut wrong_socket = fixture(root, SandboxMode::Strict);
    wrong_socket.worker_jail = true;
    let socket = root.join("fedcba543210.gh-read.sock");
    wrong_socket.linux_mounts = Some(LinuxMountPolicy {
        worker_read_broker_socket: Some(socket.clone()),
        ..Default::default()
    });

    for (name, profile, line) in [
        (
            "fence",
            uncarried,
            "sandbox_unavailable: the credentials profile's worker gh fence state cannot be reported inside bubblewrap".to_string(),
        ),
        (
            "socket",
            wrong_socket,
            format!(
                "sandbox_unavailable: invalid worker GitHub read broker socket: {}",
                socket.display()
            ),
        ),
    ] {
        let marker = root.join(format!("{name}.marker"));
        let fd_contents = root.join(format!("{name}.fd"));
        let mut cmd = launch(&launcher, &profile);
        cmd.arg("--failure-marker").arg(&marker).args(["--failure-fd", "4"]);
        install_marker(&mut cmd, &fd_contents, 4);
        let output = cmd
            .arg("--")
            .args(fd_payload("4", &sentinel, "0"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.lines().any(|candidate| candidate == line), "{name}: {stderr}");
        expect_refusal(output, &marker, &fd_contents, &line);
        assert!(!sentinel.exists(), "{name}");
    }
}

#[test]
fn bwrap_failures_remote_strict_closes_the_caller_fd_in_the_payload() {
    let dir = tempfile::tempdir().unwrap();
    let mut profile = fixture(dir.path(), SandboxMode::Strict);
    profile.read_allow = ["/usr", "/lib", "/lib64"]
        .map(PathBuf::from)
        .into_iter()
        .filter(|p| p.exists())
        .collect();
    let profile = profile.canonicalize_for_launch().unwrap();
    let marker = dir.path().join("marker");
    let fd_contents = dir.path().join("fd");
    let sentinel = profile.temp_dir.join("started");
    let mut cmd = child(
        "remote",
        &profile,
        &marker,
        &fd_payload("3", &sentinel, "78"),
    );
    install_marker(&mut cmd, &fd_contents, 3);
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    assert_eq!(fs::read(&fd_contents).unwrap(), b"");
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "started\n");
}

#[test]
fn bwrap_failures_live_inner_refusal_and_payload_status_reach_outer_callers() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let marker = root.join("marker");
    let fd_contents = root.join("fd");
    let sentinel = root.join("started");
    let mut profile = fixture(root, SandboxMode::Strict);
    let denied = root.join("checkout/mandatory");
    seed(&denied);
    profile.write_deny.push(denied);
    profile.linux_mounts = Some(LinuxMountPolicy::default());
    let run = |profile: &SandboxProfile, code, caller_marker| {
        let mut cmd = launch(&launcher, profile);
        cmd.arg("--failure-marker").arg(&marker);
        if caller_marker {
            cmd.args(["--failure-fd", "4"]);
            install_marker(&mut cmd, &fd_contents, 4);
        }
        cmd.arg("--")
            .args(fd_payload("4", &sentinel, code))
            .output()
            .unwrap()
    };
    let output = run(&profile, "78", true);
    expect_refusal(
        output,
        &marker,
        &fd_contents,
        "bubblewrap inner sandbox setup failed",
    );
    assert!(!sentinel.exists());
    let output = run(&profile, "78", false);
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("sandbox_unavailable: bubblewrap inner sandbox setup failed"));
    assert!(!sentinel.exists());
    fs::remove_file(&marker).unwrap();
    profile.mode = SandboxMode::Credentials;
    for (code, caller_marker) in [("78", true), ("27", true), ("0", false)] {
        let output = run(&profile, code, caller_marker);
        assert_eq!(
            output.status.code(),
            Some(code.parse().unwrap()),
            "{output:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(UNAVAILABLE),
            "{output:?}"
        );
        assert!(!marker.exists());
        assert_eq!(fs::read(&fd_contents).unwrap(), b"");
    }
    assert_eq!(
        fs::read_to_string(sentinel).unwrap(),
        "started\nstarted\nstarted\n"
    );
}

const CHECK_DISPOSITIONS: &str = r#"
import signal, sys
for signum, default, expected in zip(
    (signal.SIGINT, signal.SIGQUIT), (signal.default_int_handler, signal.SIG_DFL), sys.argv[1:]
):
    actual = signal.getsignal(signum)
    assert actual == (signal.SIG_IGN if expected == 'ignore' else default), (signum, expected, actual)
"#;

#[test]
fn bwrap_failures_live_transfers_inherited_signal_dispositions() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut profile = fixture(dir.path(), SandboxMode::Credentials);
    profile.linux_mounts = Some(LinuxMountPolicy::default());
    // Exercise both original dispositions for each signal, including a caller
    // that explicitly ignored SIGINT.
    for (int, quit) in [("default", "ignore"), ("ignore", "default")] {
        let payload = [
            "/usr/bin/python3",
            "-I",
            "-c",
            CHECK_DISPOSITIONS,
            int,
            quit,
        ];
        let mut command = launch(&launcher, &profile);
        command.arg("--").args(payload);
        unsafe {
            command.pre_exec(move || {
                for (signal, action) in [(libc::SIGINT, int), (libc::SIGQUIT, quit)] {
                    let disposition = if action == "ignore" {
                        libc::SIG_IGN
                    } else {
                        libc::SIG_DFL
                    };
                    if libc::signal(signal, disposition) == libc::SIG_ERR {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        passed(command.output().unwrap());
    }
}

// pty.fork creates an isolated session and controlling terminal. Ctrl-C is
// generated by that terminal, not by broadcasting a signal from the test.
const PTY_ORACLE: &str = r#"
import errno, json, os, pty, select, sys, time
mode = sys.argv[1]
argv = json.loads(sys.argv[2])
pid, master = pty.fork()
if pid == 0:
    os.execv(argv[0], argv)
seen = b''
def expect(token):
    global seen
    deadline = time.monotonic() + 10
    while token not in seen:
        ready, _, _ = select.select([master], [], [], max(0, deadline-time.monotonic()))
        assert ready, seen
        try:
            data = os.read(master, 4096)
        except OSError as error:
            assert error.errno != errno.EIO, seen
            raise
        assert data, seen
        seen += data
try:
    expect(b's6-payload-ready')
    if mode == 'job':
        os.write(master, b's6-tty-input\n')
        expect(b's6-foreground-job-done')
    else:
        os.write(master, b'\x03')
        expect(b's6-payload-received-int')
    deadline = time.monotonic() + 10
    while True:
        waited, status = os.waitpid(pid, os.WNOHANG)
        if waited:
            expected = 0 if mode == 'job' else 35
            assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == expected, (status, seen)
            break
        assert time.monotonic() < deadline, seen
        time.sleep(0.02)
finally:
    os.close(master)
"#;

const FOREGROUND_JOB: &str = r#"
import os
assert os.getpgrp() == os.tcgetpgrp(0)
assert os.getpgrp() != os.getsid(0), 'bash did not create a foreground job group'
print('s6-payload-ready', flush=True)
assert input() == 's6-tty-input'
print('s6-foreground-job-done', flush=True)
"#;

// Both markers use os.write: the harness sends Ctrl-C as soon as it reads the
// ready marker, which can be before print() returns, and a print() in the
// handler then fails with Python's reentrant-write error.
const GROUP_MEMBER: &str = r#"
import os, signal, sys
def interrupt(*_):
    os.write(1, b's6-payload-received-int\n')
    sys.exit(35)
assert os.getpgrp() == os.tcgetpgrp(0) == os.getsid(0)
signal.signal(signal.SIGINT, interrupt)
os.write(1, b's6-payload-ready\n')
signal.pause()
"#;

fn check_pty(build_command: impl Fn(&[&str]) -> Command, root: &Path) {
    for (mode, payload) in [
        (
            "job",
            vec![
                "/bin/bash",
                "--noprofile",
                "--norc",
                "-imc",
                "\"$@\"; exit $?",
                "bash",
                "/usr/bin/python3",
                "-I",
                "-c",
                FOREGROUND_JOB,
            ],
        ),
        ("group", vec!["/usr/bin/python3", "-I", "-c", GROUP_MEMBER]),
    ] {
        let command = build_command(&payload);
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        let mut oracle = Command::new("/usr/bin/python3");
        oracle.args([
            "-I",
            "-c",
            PTY_ORACLE,
            mode,
            &serde_json::to_string(&argv).unwrap(),
        ]);
        oracle.env("TERM", "dumb").current_dir(root);
        for (name, value) in command.get_envs() {
            oracle.env(name, value.unwrap());
        }
        passed(oracle.output().unwrap());
    }
}

#[test]
fn bwrap_failures_live_preserves_process_group_signals_and_pty_job_control() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut profile = fixture(dir.path(), SandboxMode::Credentials);
    profile.linux_mounts = Some(LinuxMountPolicy::default());
    check_pty(
        |payload| {
            let mut command = launch(&launcher, &profile);
            command.arg("--").args(payload);
            command
        },
        dir.path(),
    );
}

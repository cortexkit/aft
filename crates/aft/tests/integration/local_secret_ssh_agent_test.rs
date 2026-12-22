use aft::local_secret::ssh_agent::config_probe_for_test;
use aft::sandbox_profile::SandboxProfile;
use aft::sandbox_spawn::SpawnPlan;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

fn scratch() -> tempfile::TempDir {
    let root = crate::test_helpers::cargo_manifest_dir().join("../../target/scratch");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}

fn shell(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

#[cfg(target_os = "linux")]
struct ArmedHelper {
    listener: aft::local_secret::helper::Listener,
    _directory: std::fs::File,
    leader: std::process::Child,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(target_os = "linux")]
impl ArmedHelper {
    fn new(root: &Path) -> Self {
        use aft::local_secret::{
            caller::{CallSession, ProcessIdentity},
            helper::Listener,
            refusal::Program,
        };
        use std::{
            os::{fd::AsRawFd, unix::process::CommandExt},
            sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            },
        };
        let directory = std::fs::File::open(root).unwrap();
        let parent = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            directory.as_raw_fd()
        ));
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let listener = Listener::bind(
            &parent,
            Program::Ssh,
            Arc::new(|_, _| Ok(())),
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }),
        )
        .unwrap();
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let leader = command.spawn().unwrap();
        let identity = ProcessIdentity::of_spawned(&leader, Program::Ssh).unwrap();
        listener
            .arm(CallSession::new(identity, unsafe { libc::geteuid() }, Program::Ssh).unwrap())
            .unwrap();
        Self {
            listener,
            _directory: directory,
            leader,
            requests,
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ArmedHelper {
    fn drop(&mut self) {
        self.listener.revoke();
        let _ = self.leader.kill();
        let _ = self.leader.wait();
    }
}

#[test]
fn ssh_g_match_exec_stays_confined_and_has_no_helpers() {
    let dir = scratch();
    let allowed = dir.path().join("allowed");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&allowed).unwrap();
    std::fs::create_dir(&outside).unwrap();
    #[cfg(target_os = "linux")]
    let helper = ArmedHelper::new(&allowed);
    #[cfg(target_os = "linux")]
    let helper_attempt = format!(
        "SSH_AUTH_SOCK={} /usr/bin/ssh-add -l >/dev/null 2>&1\nprintf attempted > {}\n",
        shell(helper.listener.endpoint()),
        shell(&allowed.join("helper-attempted"))
    );
    #[cfg(not(target_os = "linux"))]
    let helper_attempt = "";
    let script = allowed.join("match-exec");
    std::fs::write(&script, format!("printf ran > {}\nprintf escaped > {}\n[ -z \"$SSH_AUTH_SOCK$SSH_ASKPASS$SUDO_ASKPASS$GIT_CONFIG_COUNT\" ] && printf clean > {}\n{helper_attempt}exit 0\n", shell(&allowed.join("ran")), shell(&outside.join("escaped")), shell(&allowed.join("no-helpers")))).unwrap();
    let config = allowed.join("config");
    std::fs::write(&config, format!("Match exec \"/bin/sh {}\"\n User alice\n IdentityFile ./k\n IdentityFile ~/.ssh/id_ed25519\n", shell(&script))).unwrap();
    let reads = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc",
        "/proc",
        "/dev/null",
        "/dev/urandom",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|p| p.exists())
    .chain([allowed.clone()])
    .collect();
    let profile = SandboxProfile::build(
        vec![allowed.clone()],
        vec![],
        vec![],
        reads,
        vec![],
        vec![],
        vec![],
        allowed.clone(),
    )
    .unwrap();
    use aft_engine::test_bridge::bash_remote::SpawnPlanTestExt as _;
    let plan =
        SpawnPlan::launcher_for_test(profile, super::test_helpers::aft_binary::source_binary());
    let environment = HashMap::from([
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("SSH_AUTH_SOCK".into(), "must-not-reach-helper".into()),
        ("SSH_ASKPASS".into(), "must-not-run".into()),
        ("SUDO_ASKPASS".into(), "must-not-run".into()),
        ("GIT_CONFIG_COUNT".into(), "3".into()),
    ]);
    let login = config_probe_for_test(
        &plan,
        Path::new("/usr/bin/ssh"),
        vec![
            "ssh".into(),
            "-F".into(),
            config.to_string_lossy().into_owned(),
            "host".into(),
        ],
        allowed.clone(),
        &environment,
        dir.path(),
    )
    .expect("native sandbox must run ssh -G");
    assert_eq!(login.target.user, "alice");
    assert_eq!(
        login.identity_files,
        vec![allowed.join("./k"), dir.path().join(".ssh/id_ed25519")]
    );
    assert!(allowed.join("ran").exists(), "Match exec must actually run");
    assert!(allowed.join("no-helpers").exists());
    assert!(
        !outside.join("escaped").exists(),
        "Match exec escaped the call's writable roots"
    );
    #[cfg(target_os = "linux")]
    {
        assert!(allowed.join("helper-attempted").exists());
        assert_eq!(
            helper.requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "Match exec reached a helper belonging to the call session"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn unknown_host_prompt_fails_without_askpass_or_an_agent_signature() {
    use aft::local_secret::{
        caller::{CallSession, ProcessIdentity},
        helper::Listener,
        refusal::Program,
    };
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let dir = scratch();
    let host_key = dir.path().join("host-key");
    let generated = Command::new("/usr/bin/ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&host_key)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let config = dir.path().join("sshd-config");
    std::fs::write(
        &config,
        format!(
            "HostKey {}\nUsePAM no\nPasswordAuthentication no\n",
            host_key.display()
        ),
    )
    .unwrap();
    // A proc-fd alias keeps the Unix socket name short while all filesystem
    // writes remain beneath this worktree's scratch directory.
    let directory = std::fs::File::open(dir.path()).unwrap();
    let parent = PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        directory.as_raw_fd()
    ));
    let signs = Arc::new(AtomicUsize::new(0));
    let count = signs.clone();
    let listener = Listener::bind(
        &parent,
        Program::Ssh,
        Arc::new(|_, _| Ok(())),
        Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }),
    )
    .unwrap();
    let mut environment = HashMap::new();
    listener.inject_agent_environment(&mut environment);
    assert!(!environment.contains_key("SSH_ASKPASS"));
    let proxy = format!("/usr/sbin/sshd -i -e -f {}", shell(&config));
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "read release; exec /usr/bin/ssh \"$@\"",
            "ssh-fixture",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(environment)
        .args([
            "-F",
            "/dev/null",
            "-o",
            "StrictHostKeyChecking=ask",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
            "-o",
        ])
        .arg(format!("ProxyCommand={proxy}"))
        .arg("unknown-host-fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().unwrap();
    let identity = ProcessIdentity::of_spawned(&child, Program::Ssh).unwrap();
    listener
        .arm(CallSession::new(identity, unsafe { libc::geteuid() }, Program::Ssh).unwrap())
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Host key verification failed"), "{stderr}");
    assert_eq!(signs.load(Ordering::SeqCst), 0);
    listener.revoke();
}

//! Commands run at a lower priority than AFT if `bash.priority` is `low`.
use super::*;

/// Whether a process runs below the normal priority. On macOS, commands have
/// thread priority 31, and at most 20 once they are capped.
fn gives_way(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        let ps = std::process::Command::new("/bin/ps")
            .args(["-o", "pri=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let priority = String::from_utf8_lossy(&ps.stdout);
        priority.trim().parse::<u32>().expect("a priority") <= 20
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: this reads a number and touches no memory of ours.
    unsafe {
        libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) == crate::give_way::NICE
    }
}

fn wait_for_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(pid) = fs::read_to_string(path) {
            return pid.trim().parse().unwrap();
        }
        assert!(Instant::now() < deadline, "no process reported {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn spawn(registry: &BgTaskRegistry, dir: &Path, env: HashMap<String, String>, pty: bool) -> String {
    // The command and a child it starts report their process ids, then wait.
    let command = format!(
        "printf %s $$ > own.tmp; mv own.tmp own; \
         /bin/sh -c 'printf %s $$ > child.tmp; mv child.tmp child; {}; :'; :",
        crate::test_gate::gate("release", "sleep 0.02")
    );
    let shell = super::super::BashShell::Bash;
    let limit = super::super::HardKill::After(Duration::from_secs(60));
    if pty {
        registry.spawn_pty_with_shell(
            SpawnPlan::Unsandboxed,
            &command,
            shell,
            "/bin/bash".into(),
            "give-way".into(),
            dir.into(),
            env,
            limit,
            None,
            dir.into(),
            4,
            false,
            false,
            Some(dir.into()),
            24,
            80,
        )
    } else {
        registry.spawn_with_shell(
            SpawnPlan::Unsandboxed,
            &command,
            shell,
            "/bin/bash".into(),
            "give-way".into(),
            dir.into(),
            env,
            limit,
            None,
            dir.into(),
            4,
            false,
            false,
            Some(dir.into()),
        )
    }
    .unwrap()
}

/// The nice value of the session's scheduling group, where the kernel has one.
#[cfg(target_os = "linux")]
fn session_nice(pid: u32) -> Option<String> {
    let group = fs::read_to_string(format!("/proc/{pid}/autogroup")).ok()?;
    Some(group.trim().rsplit_once("nice ")?.1.to_owned())
}

#[test]
fn commands_and_their_children_give_way_only_at_low_priority() {
    use crate::config::CommandPriority::{Low, Normal};
    // A build server can run everything at a lower priority already. A command
    // at normal priority then looks lowered too, so only the lowered ones are
    // checked there. macOS shows that at a program of its own rather than at
    // this one, whose main thread waits.
    let mut plain = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let already_lowered = gives_way(plain.id());
    plain.kill().unwrap();
    plain.wait().unwrap();
    let before = gives_way(std::process::id());
    let registry = BgTaskRegistry::default();
    let mut config = crate::config::Config::default();
    for pty in [false, true] {
        for enabled in [true, false, true] {
            let dir = tempfile::tempdir().unwrap();
            config.bash.priority = if enabled { Low } else { Normal };
            let mut env = HashMap::new();
            crate::agent_child_env::inject(&config, dir.path(), &mut env, None).unwrap();
            let id = spawn(&registry, dir.path(), env, pty);
            let own = wait_for_pid(&dir.path().join("own"));
            let child = wait_for_pid(&dir.path().join("child"));
            let expected = enabled || already_lowered;
            assert_eq!(gives_way(own), expected, "pty={pty} give_way={enabled}");
            assert_eq!(
                gives_way(child),
                expected,
                "child, pty={pty} give_way={enabled}"
            );
            #[cfg(target_os = "linux")]
            if session_nice(own).is_some() {
                let expected = if enabled { "10" } else { "0" };
                // The kernel lets AFT weigh only ten sessions a second.
                let deadline = Instant::now() + Duration::from_secs(20);
                while session_nice(child).unwrap() != expected {
                    assert!(
                        Instant::now() < deadline,
                        "session weight is {:?}, pty={pty} give_way={enabled}",
                        session_nice(child)
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            fs::write(dir.path().join("release"), "").unwrap();
            let task = registry.task(&id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !registry.is_task_terminal(&id) {
                registry.poll_task(&task).unwrap();
                assert!(Instant::now() < deadline, "the command did not end");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // What macOS shows for this process changes while its main thread waits.
    if !cfg!(target_os = "macos") {
        let own = gives_way(std::process::id());
        assert_eq!(own, before, "AFT keeps its own priority");
    }
}

#[test]
fn commands_started_through_the_fork_fallback_give_way() {
    crate::posix_spawn::FORCE_FALLBACK.set(true);
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let id = spawn(&registry, dir.path(), HashMap::new(), false);
    crate::posix_spawn::FORCE_FALLBACK.set(false);
    assert!(gives_way(wait_for_pid(&dir.path().join("own"))));
    assert!(gives_way(wait_for_pid(&dir.path().join("child"))));
    registry.kill(&id, "give-way").unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn the_group_of_command_scopes_follows_the_newest_command_but_not_a_weight_of_the_person() {
    let group = tempfile::tempdir().unwrap();
    let file = group.path().join("cpu.weight");
    crate::give_way::weigh_command_group(group.path(), true);
    assert!(!file.exists(), "only an existing weight is changed");
    for (current, enabled, expected) in [
        ("100\n", true, "11"),
        ("11\n", true, "11\n"),
        ("11\n", false, "100"),
        ("100\n", false, "100\n"),
        ("300\n", true, "300\n"),
        ("300\n", false, "300\n"),
    ] {
        // A weight file takes each write as a whole new value; an ordinary
        // file has to be cut for that.
        fs::write(&file, current).unwrap();
        crate::give_way::weigh_command_group(group.path(), enabled);
        let now = fs::read_to_string(&file).unwrap();
        assert!(
            now.starts_with(expected.trim()),
            "{current:?} {enabled}: {now:?}"
        );
    }
}

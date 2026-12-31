//! Every way AFT stops a local command on macOS also ends the descendants that
//! left the command's process group, and says so when it could not check them.
//!
//! The tests send no signals themselves. Every process they start exits on its
//! own within a minute, so a failing test leaves nothing behind for long.

use super::*;

const SESSION: &str = "session";
const UNCONFIRMED: &str =
    "AFT could not confirm that all child processes stopped; some may still be running.";

/// Job control gives the background `sleep` a process group of its own while
/// its parent, the shell that started it, keeps running. After reporting the
/// child the shell only uses builtins: a program that exits just while AFT lists
/// the descendants makes that list incomplete.
const ESCAPED_CHILD: &str = "/bin/bash -c 'set -m; sleep 45 & echo $! > child; wait'";

type Stop = fn(&BgTaskRegistry, &str);

/// Every caller that ends a running local command.
const STOPS: [(&str, BgTaskStatus, Stop); 7] = [
    ("bash_kill", BgTaskStatus::Killed, |registry, id| {
        registry.kill(id, SESSION).unwrap();
    }),
    ("the person's Stop", BgTaskStatus::Killed, |registry, id| {
        assert_eq!(registry.stop_by_person(id), Some(ShellStop::Stopped));
    }),
    (
        "the end of a session",
        BgTaskStatus::Killed,
        |registry, id| {
            registry.kill_for_scope_revocation(id, SESSION).unwrap();
        },
    ),
    ("the end of a run", BgTaskStatus::Killed, |registry, id| {
        registry.kill_for_run_end(id, SESSION).unwrap();
    }),
    ("a withdrawn call", BgTaskStatus::Killed, |registry, id| {
        registry.kill_withdrawn(id, false).unwrap();
    }),
    ("the output limit", BgTaskStatus::Failed, |registry, id| {
        registry.kill_for_output(&registry.task_for_test(id).unwrap());
    }),
    ("the time limit", BgTaskStatus::TimedOut, |registry, id| {
        registry.kill_for_timeout(id, SESSION).unwrap();
    }),
];

fn registry() -> BgTaskRegistry {
    let registry = BgTaskRegistry::default();
    // Keep the watchdog away: each test, not a background pass, runs the stop.
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    registry
}

fn spawn(registry: &BgTaskRegistry, dir: &Path, command: &str, pty: bool) -> String {
    let limit = crate::bash_background::HardKill::After(Duration::from_secs(60));
    let session = SESSION.to_string();
    let (workdir, storage, root) = (
        dir.to_path_buf(),
        dir.to_path_buf(),
        Some(dir.to_path_buf()),
    );
    if pty {
        registry.spawn_pty(
            SpawnPlan::Unsandboxed,
            command,
            session,
            workdir,
            HashMap::new(),
            limit,
            None,
            storage,
            10,
            true,
            false,
            root,
            24,
            80,
        )
    } else {
        registry.spawn(
            SpawnPlan::Unsandboxed,
            command,
            session,
            workdir,
            HashMap::new(),
            limit,
            None,
            storage,
            10,
            true,
            false,
            root,
        )
    }
    .unwrap()
}

fn within(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !check() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// The child's identity once it runs in a group that is not the command's.
fn escaped_child(registry: &BgTaskRegistry, id: &str, dir: &Path) -> ProcessIdentity {
    let file = dir.join("child");
    let mut text = String::new();
    assert!(
        within(Duration::from_secs(15), || {
            text = std::fs::read_to_string(&file).unwrap_or_default();
            text.ends_with('\n')
        }),
        "the command did not start its child"
    );
    let pid: i32 = text.trim().parse().unwrap();
    let task = registry.task_for_test(id).unwrap();
    let group = task.lock_state().unwrap().metadata.pgid.unwrap();
    // SAFETY: getpgid only reads the process table.
    let own_group = unsafe { libc::getpgid(pid) };
    assert_eq!(own_group, pid, "the child must lead its own group");
    assert_ne!(own_group, group, "the child must be outside the command's");
    ProcessIdentity::of(pid as u32).unwrap()
}

fn running(child: &ProcessIdentity) -> bool {
    !crate::bash_background::process::has_exited(child.pid)
        && ProcessIdentity::of(child.pid).is_some_and(|now| child.same_process(&now))
}

fn finished(registry: &BgTaskRegistry, id: &str) -> BgTaskSnapshot {
    let mut snapshot = None;
    assert!(
        within(Duration::from_secs(15), || {
            let now = registry.status(id, SESSION, None, None, 0).unwrap();
            let done = now.info.status.is_terminal();
            snapshot = Some(now);
            done
        }),
        "the task never finished: {snapshot:?}"
    );
    snapshot.unwrap()
}

#[test]
fn macos_every_stop_ends_a_child_in_its_own_group() {
    let mut survived = Vec::new();
    for pty in [false, true] {
        for (name, status, stop) in STOPS {
            let case = format!("{name}, pty={pty}");
            let registry = registry();
            let dir = tempfile::tempdir().unwrap();
            let id = spawn(&registry, dir.path(), ESCAPED_CHILD, pty);
            let child = escaped_child(&registry, &id, dir.path());

            stop(&registry, &id);

            let snapshot = finished(&registry, &id);
            assert_eq!(snapshot.info.status, status, "{case}");
            assert_eq!(snapshot.timeout_cleanup_warning(), None, "{case}");
            if !within(Duration::from_secs(2), || !running(&child)) {
                survived.push(case);
            }
        }
    }
    assert!(survived.is_empty(), "the child survived: {survived:#?}");
}

/// `nohup` and `disown` only guard against a hangup. Their programs are still
/// the command's children, so a stop ends them as a time limit does. Apple's
/// `nohup` can refuse to run without a console, so the test ignores the hangup
/// itself.
#[test]
fn macos_stop_ends_nohup_and_disowned_children() {
    for (name, start) in [
        (
            "nohup",
            "(trap \"\" HUP; exec sleep 45) >/dev/null 2>&1 & child=$!;",
        ),
        ("disown", "sleep 45 & child=$!; disown;"),
    ] {
        let command =
            format!("/bin/bash -c 'set -m; {start} sleep 45 & echo $child > child; wait'");
        for (stopped_by, _, stop) in [&STOPS[0], &STOPS[6]] {
            let registry = registry();
            let dir = tempfile::tempdir().unwrap();
            let id = spawn(&registry, dir.path(), &command, false);
            let child = escaped_child(&registry, &id, dir.path());
            stop(&registry, &id);
            assert!(
                within(Duration::from_secs(2), || !running(&child)),
                "{stopped_by}: the {name} child survived"
            );
        }
    }
}

/// A program whose parent has already exited belongs to launchd. Nothing ties it
/// to the command any more, so neither a stop nor a time limit touches it.
#[test]
fn macos_stop_leaves_a_child_it_cannot_prove() {
    let command = "/bin/bash -c 'set -m; sleep 20 & echo $! > child'; sleep 45";
    for (name, _, stop) in [&STOPS[0], &STOPS[6]] {
        let registry = registry();
        let dir = tempfile::tempdir().unwrap();
        let id = spawn(&registry, dir.path(), command, false);
        let child = escaped_child(&registry, &id, dir.path());
        assert!(
            within(Duration::from_secs(10), || {
                aft_base::fs_lock::macos_kinfo(child.pid).is_some_and(|info| info.ppid == 1)
            }),
            "the child was not handed to launchd"
        );
        stop(&registry, &id);
        assert!(
            running(&child),
            "{name}: signaled a process it cannot prove"
        );
    }
}

/// A command that an earlier AFT started is not this AFT's child, so its
/// descendants can't be proven. They are left alone and the stop says so
/// wherever its outcome appears.
#[test]
fn macos_stop_that_cannot_check_descendants_says_so() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let command = ESCAPED_CHILD.replace("45", "20");
    let id = spawn(&registry, dir.path(), &command, false);
    let child = escaped_child(&registry, &id, dir.path());
    let task = registry.task_for_test(&id).unwrap();
    let mut own_child = match &mut task.lock_state().unwrap().runtime {
        TaskRuntime::Piped(slot) => slot.take().unwrap(),
        TaskRuntime::Pty(_) => panic!("not a piped task"),
    };

    let killed = registry.kill(&id, SESSION).unwrap();
    let _ = own_child.wait();

    assert!(running(&child), "signaled a process it could not prove");
    assert_eq!(killed.info.status, BgTaskStatus::Killed);
    assert_eq!(killed.kill_state_warning.as_deref(), Some(UNCONFIRMED));
    let status = registry.status(&id, SESSION, None, None, 0).unwrap();
    assert_eq!(status.timeout_cleanup_warning(), Some(UNCONFIRMED));
}

/// With nothing outside the group, a stop waits for nothing new.
#[test]
fn macos_stop_with_nothing_to_find_stays_quick() {
    for pty in [false, true] {
        let registry = registry();
        let dir = tempfile::tempdir().unwrap();
        let id = spawn(&registry, dir.path(), ": > ready; exec sleep 45", pty);
        let ready = dir.path().join("ready");
        assert!(within(Duration::from_secs(15), || ready.is_file()));
        let started = Instant::now();
        let killed = registry.kill(&id, SESSION).unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(1_500), "pty={pty}: {took:?}");
        assert_eq!(killed.kill_state_warning, None, "pty={pty}");
    }
}

/// A command that ended on its own keeps what it left running in another
/// group. Neither its time limit nor a later stop goes after it.
#[test]
fn macos_stop_leaves_what_a_finished_command_left_running() {
    for pty in [false, true] {
        let registry = registry();
        let dir = tempfile::tempdir().unwrap();
        let command = "/bin/bash -c 'set -m; trap \"\" HUP; sleep 20 </dev/null >/dev/null 2>&1 & \
                       echo $! > child; \
                       while [ ! -e go ]; do sleep 0.1; done'";
        let id = spawn(&registry, dir.path(), command, pty);
        let child = escaped_child(&registry, &id, dir.path());
        std::fs::write(dir.path().join("go"), "").unwrap();
        let exit = registry.task_for_test(&id).unwrap().paths.exit.clone();
        assert!(
            within(Duration::from_secs(15), || {
                std::fs::read_to_string(&exit).is_ok_and(|code| !code.is_empty())
            }),
            "pty={pty}: the command did not finish"
        );
        registry.kill(&id, SESSION).unwrap();
        let snapshot = finished(&registry, &id);
        assert_eq!(snapshot.info.status, BgTaskStatus::Completed, "pty={pty}");
        assert_eq!(snapshot.timeout_cleanup_warning(), None, "pty={pty}");
        assert!(
            running(&child),
            "pty={pty}: a finished command lost a child"
        );
    }
}

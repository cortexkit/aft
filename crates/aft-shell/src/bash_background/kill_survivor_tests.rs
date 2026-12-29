//! What a kill reports when members of the task's process group are still
//! running after the group SIGKILL.
//!
//! AFT cannot signal a process owned by another user (`killpg` gets EPERM for
//! it), so a root process started through `sudo` survives the kill. The
//! report must name such a survivor instead of describing a clean kill, list
//! nothing when the group is gone, and give a reason when it cannot tell.

use super::*;
use crate::bash_background::process::test_hooks;
use crate::bash_background::process::LIVE_DESCENDANT_CAP;

const SESSION: &str = "session";

/// A process that has exited but whose parent has not reaped it yet (a
/// zombie) is not a survivor: `killpg(pgid, 0)` still succeeds for it, so the
/// settlement after a kill only ends once the group listing stops counting it.
/// Counting it could make a kill wait past the point where the whole group had
/// exited.
#[cfg(target_os = "macos")]
#[test]
fn a_group_holding_only_an_unreaped_child_is_not_reported_as_live() {
    let child = crate::bash_background::process::spawn_unreaped_zombie_for_test();
    // A zombie cannot leave its group, and the child runs no code of its own.
    let group = unsafe { libc::getpgrp() };
    assert_eq!(
        unsafe { libc::killpg(group, 0) },
        0,
        "the group probe still finds this process's group"
    );

    let listing = live_process_group_members(group).expect("the group must be listable");

    assert!(
        listing
            .members
            .iter()
            .all(|member| member.pid != child.id()),
        "the exited child was reported as a live member: {:?}",
        listing
            .members
            .iter()
            .filter(|member| member.pid == child.id())
            .collect::<Vec<_>>()
    );
}

/// A process that ignores SIGTERM, so it outlives the kill whenever the group
/// SIGKILL does not reach it.
const TERM_IGNORING: &str = "trap '' TERM; touch ready; exec sleep 30";

fn registry() -> BgTaskRegistry {
    let registry = BgTaskRegistry::default();
    // Keep the watchdog away: each test, not a background pass, runs the kill.
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    registry
}

fn spawn_for_kill(registry: &BgTaskRegistry, dir: &Path, command: &str) -> String {
    spawn_for_kill_with_env(registry, dir, command, HashMap::new())
}

fn spawn_for_kill_with_env(
    registry: &BgTaskRegistry,
    dir: &Path,
    command: &str,
    env: HashMap<String, String>,
) -> String {
    registry
        .spawn(
            SpawnPlan::Unsandboxed,
            command,
            SESSION.to_string(),
            dir.to_path_buf(),
            env,
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.to_path_buf(),
            10,
            true,
            false,
            Some(dir.to_path_buf()),
        )
        .unwrap()
}

fn wait_for_file(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn task_pgid(registry: &BgTaskRegistry, task_id: &str) -> i32 {
    registry
        .task_for_test(task_id)
        .unwrap()
        .lock_state()
        .unwrap()
        .metadata
        .pgid
        .unwrap()
}

#[test]
fn scope_end_stops_three_commands_in_one_grace_window() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let stamp = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "owner".into(),
        },
        "cleanup-window",
        1,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true);
    let mut tasks = Vec::new();
    let mut reapers = Vec::new();
    for index in 0..3 {
        // Each handler records TERM before ignoring further signals. All
        // handlers must start before any command receives the final SIGKILL.
        let command = format!(
            "trap 'trap \"\" TERM; touch term-{index}; while ! test -f term-0 || ! test -f term-1 || ! test -f term-2; do sleep 0.02; done; touch overlap-{index}; exec sleep 30' TERM; touch ready-{index}; while :; do sleep 0.05; done"
        );
        let task_id = with_scope_spawn(Some(stamp.clone()), || {
            spawn_for_kill(&registry, dir.path(), &command)
        });
        reapers.push(ReapGroup(task_pgid(&registry, &task_id)));
        tasks.push(task_id);
    }
    for index in 0..3 {
        wait_for_file(
            &dir.path().join(format!("ready-{index}")),
            "command did not start",
        );
    }
    let stopping = Instant::now();
    registry.kill_scope(&stamp);
    let elapsed = stopping.elapsed();
    assert!(elapsed >= Duration::from_secs(2));
    // The handler barrier proves overlap independently of scheduling speed;
    // leave a wide wall-clock bound for loaded CI hosts.
    assert!(
        elapsed < Duration::from_secs(15),
        "scope stop took {elapsed:?}"
    );
    for index in 0..3 {
        assert!(
            dir.path().join(format!("overlap-{index}")).exists(),
            "TERM waits were serialized"
        );
    }
    for task_id in tasks {
        let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
        assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
        assert_eq!(snapshot.exit_code, Some(137));
    }
}

#[test]
fn personal_subagent_scope_end_leaves_the_main_chat_command_running() {
    use subc_protocol::scope::{ParentState, ScopeAttributes, ScopeKind, ScopeParent, ScopeStamp};
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let stamp = |scope_ref, kind| {
        ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "thalamus-harness".into(),
            },
            scope_ref,
            1,
            kind,
        )
        .with_owner_authorized(true)
        .with_attributes(ScopeAttributes::new().with_personal(true))
    };
    let main = stamp("personal-main", ScopeKind::Head);
    let child = stamp("personal-child", ScopeKind::Worker)
        .with_parent(Some(ScopeParent::new(
            main.owner.clone(),
            &main.scope_ref,
            main.scope_epoch,
        )))
        .with_parent_state(Some(ParentState::Linked));
    let spawn = |stamp, command| {
        let task = with_scope_spawn(Some(stamp), || {
            spawn_for_kill(&registry, dir.path(), command)
        });
        let reaper = ReapGroup(task_pgid(&registry, &task));
        (task, reaper)
    };
    let (main_id, _main_reaper) = spawn(main.clone(), "touch main-ready; exec sleep 30");
    let (child_id, _child_reaper) = spawn(child.clone(), "touch child-ready; exec sleep 30");
    for path in ["main-ready", "child-ready"] {
        wait_for_file(&dir.path().join(path), "personal command did not start");
    }
    registry.kill_scope(&child);
    let status = |task| {
        registry
            .status(task, SESSION, None, None, 0)
            .unwrap()
            .info
            .status
    };
    assert_eq!(status(&child_id), BgTaskStatus::Killed);
    assert_eq!(status(&main_id), BgTaskStatus::Running);
    registry.kill_scope(&main);
}

fn completion_for(registry: &BgTaskRegistry, task_id: &str) -> BgCompletion {
    let completions = registry
        .pending_completions_for_session(SESSION)
        .into_iter()
        .filter(|completion| completion.task_id == task_id)
        .collect::<Vec<_>>();
    assert_eq!(completions.len(), 1, "{completions:?}");
    completions.into_iter().next().unwrap()
}

/// SIGKILLs the group when dropped, so a red assertion leaves no survivor.
struct ReapGroup(i32);

impl Drop for ReapGroup {
    fn drop(&mut self) {
        unsafe {
            libc::killpg(self.0, libc::SIGKILL);
        }
    }
}

fn current_user() -> String {
    let uid = unsafe { libc::getuid() };
    std::process::Command::new("id")
        .arg("-un")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| uid.to_string())
}

/// The kill's group SIGKILL reaches no member here, which is what the kernel
/// does for members owned by another user (EPERM). The TERM-ignoring `sleep`
/// is still running afterwards, and both the task and its completion notice
/// must say so with its pid, owner and command.
#[test]
fn timeout_kill_names_a_survivor_the_group_kill_could_not_reach() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    let members = snapshot
        .live_descendants
        .clone()
        .expect("a completed check of the group is a list, not null");
    assert_eq!(members.len(), 1, "{members:?}");
    let survivor = &members[0];
    assert_eq!(survivor.comm, "sleep");
    assert_eq!(survivor.user.as_deref(), Some(current_user().as_str()));
    assert_eq!(survivor.command.as_deref(), Some("sleep …"));
    assert_eq!(snapshot.live_descendants_unavailable, None);
    let expected = format!(
        "1 process survived the kill and is still running: pid {}, user {}, `sleep …`. AFT cannot signal processes owned by another user.",
        survivor.pid,
        current_user()
    );
    assert_eq!(
        snapshot.live_descendants_summary.as_deref(),
        Some(expected.as_str())
    );
    let completion = completion_for(&registry, &task_id);
    assert_eq!(
        completion.live_descendants_summary.as_deref(),
        Some(expected.as_str()),
        "the completion notice must name the survivor too"
    );
}

/// `bash_kill` on a running task takes the same path as a timeout.
#[test]
fn bash_kill_names_a_survivor_the_group_kill_could_not_reach() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);

    let snapshot = registry.kill(&task_id, SESSION).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    let summary = snapshot.live_descendants_summary.unwrap_or_default();
    assert!(
        summary.starts_with("1 process survived the kill and is still running: pid "),
        "{summary}"
    );
}

#[test]
fn bash_kill_stops_the_group_when_saving_killing_fails() {
    use super::super::persistence::{with_task_io_fault, TaskIoFault};

    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(
        &registry,
        dir.path(),
        "sleep 30 & echo $! > child.tmp && mv child.tmp child.pid; wait",
    );
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let pid_file = dir.path().join("child.pid");
    wait_for_file(&pid_file, "the descendant did not start");
    let child_pid = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::getpgid(child_pid) }, pgid);

    let result = with_task_io_fault(TaskIoFault::KillingEnospc, || {
        registry.kill(&task_id, SESSION)
    });
    assert!(
        live_process_group_members(pgid).is_ok_and(|group| group.is_clean()),
        "the process group is still running: {result:?}"
    );
    let stopped = result.unwrap();
    assert_eq!(stopped.info.status, BgTaskStatus::Killed);
    let warning = stopped.kill_state_warning.unwrap();
    assert_eq!(
        warning,
        "The command was stopped, but AFT could not save its state: No space left on device."
    );
    let second = registry.kill(&task_id, SESSION).unwrap();
    assert!(!second.kill_signaled);
    assert!(second.kill_state_warning.is_none());
}

/// A command that finished on its own but left a TERM-ignoring process in
/// its group: `bash_kill` signals that survivor, and if it is still running
/// afterwards the task says it survived the kill.
#[test]
fn bash_kill_of_a_finished_task_names_what_survived_it() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(
        &registry,
        dir.path(),
        &format!(
            "(trap '' TERM; touch ready; exec sleep 30) & {}",
            crate::test_gate::gate("ready", "sleep 0.01")
        ),
    );
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal()
            && snapshot
                .live_descendants
                .as_ref()
                .is_some_and(|members| !members.is_empty())
        {
            break;
        }
        assert!(Instant::now() < deadline, "the task did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    test_hooks::deny_sigkill(pgid);

    let snapshot = registry.kill(&task_id, SESSION).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    let summary = snapshot.live_descendants_summary.unwrap_or_default();
    assert!(
        summary.starts_with("1 process survived the kill and is still running: pid "),
        "{summary}"
    );
}

#[test]
fn finished_foreground_nohup_child_survives_replay_and_cleanup_until_explicit_kill() {
    let dir = tempfile::tempdir().unwrap();
    let old = registry();
    // Apple's nohup can refuse to run without a console. Ignore SIGHUP
    // directly on macOS, without moving the child to another process group.
    #[cfg(target_os = "macos")]
    let nohup = r#"/bin/bash -c 'trap "" HUP; exec "$@"' bash"#;
    #[cfg(not(target_os = "macos"))]
    let nohup = "/usr/bin/nohup";
    // Wait for the child to start before the foreground shell exits.
    let command = format!(
        r#"
{nohup} /bin/bash -c ': > ready; exec /bin/sleep 60' > child.log 2>&1 < /dev/null &
pid=$!
printf '%s\n' "$pid" > child.pid
while [ ! -f ready ] && kill -0 "$pid" 2>/dev/null; do /bin/sleep 0.02; done
[ -f ready ]
"#
    );
    let task_id = old
        .spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed,
            &command,
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            SESSION.into(),
            dir.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            dir.path().into(),
            super::super::TaskSlot::Foreground,
            false,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let pgid = task_pgid(&old, &task_id);
    let _reap = ReapGroup(pgid);

    let deadline = Instant::now() + Duration::from_secs(15);
    let completed = loop {
        let snapshot = old.status(&task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal() && snapshot.live_descendants.is_some() {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the foreground task did not finish: {snapshot:?}; nohup output: {:?}",
            fs::read_to_string(dir.path().join("child.log"))
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        completed.info.status,
        BgTaskStatus::Completed,
        "foreground snapshot: {completed:?}; nohup output: {:?}",
        fs::read_to_string(dir.path().join("child.log"))
    );
    assert_eq!(
        completed.exit_code,
        Some(0),
        "foreground output: {}; nohup output: {:?}",
        completed.output_preview,
        fs::read_to_string(dir.path().join("child.log"))
    );
    let child_pid: u32 = fs::read_to_string(dir.path().join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child_is_in_group = || {
        live_process_group_members(pgid)
            .unwrap()
            .members
            .iter()
            .any(|member| member.pid == child_pid)
    };
    assert!(child_is_in_group(), "nohup child did not outlive the task");

    old.detach();
    drop(old);
    let restarted = registry();
    restarted.replay_session(dir.path(), SESSION).unwrap();
    assert!(child_is_in_group(), "replay killed the nohup child");
    super::super::watchdog::run_cleanup([restarted.clone()]);
    restarted.maybe_gc_persisted(dir.path()).unwrap();
    assert!(child_is_in_group(), "periodic GC killed the nohup child");

    let (killed, logs) = crate::logging::capture_log_lines(|| restarted.kill(&task_id, SESSION));
    let killed = killed.unwrap();
    assert_eq!(killed.info.status, BgTaskStatus::Completed);
    assert_eq!(killed.exit_code, Some(0));
    assert!(!child_is_in_group(), "explicit kill left the child running");
    assert!(
        logs.iter().any(|line| line.contains(&format!(
            "bash kill task={task_id} pid=unknown pgid=Some({pgid}) target=pgid reason=\"kill_requested\""
        ))),
        "kill attempt was not logged: {logs:?}"
    );
}

/// The control case: the group SIGKILL reaches the TERM-ignoring process, the
/// group is empty afterwards, and the check reports an empty list, not null.
#[test]
fn timeout_kill_of_an_emptied_group_reports_an_empty_list() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let _reap = ReapGroup(task_pgid(&registry, &task_id));

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    assert_eq!(snapshot.live_descendants, Some(Vec::new()));
    assert_eq!(snapshot.live_descendants_unavailable, None);
    assert_eq!(snapshot.live_descendants_summary, None);
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.live_descendants, Some(Vec::new()));
    assert_eq!(completion.live_descendants_unavailable, None);
}

/// When the group cannot be listed, the task says it could not check and
/// why, instead of an empty list that would read as a clean kill.
#[test]
fn timeout_kill_whose_group_cannot_be_listed_reports_null_with_a_reason() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::fail_listing(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    assert_eq!(snapshot.live_descendants, None);
    assert_eq!(
        snapshot.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingFailed)
    );
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.live_descendants, None);
    assert_eq!(
        completion.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingFailed)
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["live_descendants_unavailable"], "listing_failed");
}

fn assert_incomplete_listing_is_not_a_clean_kill(hide: fn(i32)) {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);
    hide(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    assert_eq!(
        snapshot.live_descendants, None,
        "a group that is still alive but lists nobody is not a clean kill"
    );
    assert_eq!(
        snapshot.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.live_descendants, None);
    assert_eq!(
        completion.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["live_descendants_unavailable"], "listing_incomplete");
}

/// A survivor the listing cannot see (`/proc` mounted with `hidepid=2`, where
/// another user's processes are left out) while the group probe says the group
/// is still alive.
#[test]
fn timeout_kill_with_invisible_survivors_reports_an_incomplete_listing() {
    assert_incomplete_listing_is_not_a_clean_kill(test_hooks::hide_members);
}

/// A survivor whose `/proc/<pid>/stat` cannot be read (`hidepid=1`).
#[cfg(target_os = "linux")]
#[test]
fn timeout_kill_with_unreadable_survivors_reports_an_incomplete_listing() {
    assert_incomplete_listing_is_not_a_clean_kill(test_hooks::make_members_unreadable);
}

/// Hiding members does not turn a kill that emptied the group into an
/// unknown: the group probe already says the group is gone.
#[test]
fn hidden_members_of_an_emptied_group_still_report_an_empty_list() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::hide_members(pgid);
    test_hooks::make_members_unreadable(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    assert_eq!(snapshot.live_descendants, Some(Vec::new()));
    assert_eq!(snapshot.live_descendants_unavailable, None);
}

/// A process outside the task's group is unreadable (`/proc` mounted
/// `hidepid=1` hides other users' processes) while the group's own survivor is
/// readable. The listing is incomplete, but the survivor it did find is kept
/// and named next to the incomplete reason, not discarded.
#[cfg(target_os = "linux")]
#[test]
fn an_incomplete_listing_keeps_the_survivors_it_found() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);
    test_hooks::make_outsiders_unreadable(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();

    let members = snapshot
        .live_descendants
        .clone()
        .expect("the survivors found must be kept");
    assert_eq!(members.len(), 1, "{members:?}");
    assert_eq!(members[0].comm, "sleep");
    assert_eq!(
        snapshot.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    let expected = format!(
        "1 process survived the kill and is still running: pid {}, user {}, `sleep …`. AFT cannot signal processes owned by another user. AFT could not read every process in the task's group, so others may also be running.",
        members[0].pid,
        current_user()
    );
    assert_eq!(
        snapshot.live_descendants_summary.as_deref(),
        Some(expected.as_str())
    );
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.live_descendants, Some(members));
    assert_eq!(
        completion.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    assert_eq!(
        completion.live_descendants_summary.as_deref(),
        Some(expected.as_str())
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["live_descendants"][0]["comm"], "sleep");
    assert_eq!(json["live_descendants_unavailable"], "listing_incomplete");
}

/// Whether a process has exited (gone, or a zombie waiting to be reaped).
fn process_exited(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    return std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(") ")
            .is_some_and(|close| stat[close + 2..].starts_with('Z'))
    });
    #[cfg(not(target_os = "linux"))]
    false
}

/// Start a command that leaves a TERM-ignoring survivor in its group, install
/// `hide` for the group, then let the command finish on its own. Returns the
/// task, the survivor's pid and the group once the task's end-of-run check has
/// recorded an incomplete listing.
fn finish_leaving_a_survivor(
    registry: &BgTaskRegistry,
    dir: &Path,
    hide: fn(i32),
) -> (String, i32, i32, BgTaskSnapshot) {
    let task_id = spawn_for_kill(
        registry,
        dir,
        // Write the pid to a temp file and rename it, so the reader never sees
        // the file between its creation and the write (an empty read failed once).
        &format!("sh -c 'trap \"\" TERM; echo $$ > survivor.pid.tmp && mv survivor.pid.tmp survivor.pid; exec sleep 30' & {}", crate::test_gate::gate("go", "sleep 0.01")),
    );
    wait_for_file(&dir.join("survivor.pid"), "the survivor did not start");
    let survivor = std::fs::read_to_string(dir.join("survivor.pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    let pgid = task_pgid(registry, &task_id);
    hide(pgid);
    std::fs::write(dir.join("go"), "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let finished = loop {
        let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal() && snapshot.live_descendants_unavailable.is_some() {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "the task did not finish");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(finished.info.status, BgTaskStatus::Completed);
    assert_eq!(
        finished.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    assert!(!process_exited(survivor), "the survivor must be running");
    (task_id, survivor, pgid, finished)
}

fn wait_for_exit(pid: i32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !process_exited(pid) {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A command finished on its own, leaving a TERM-ignoring survivor. Another
/// user's process was unreadable, so the listing at its end was incomplete,
/// but it did find the survivor and recorded who it is. An explicit
/// `bash_kill` signals the group on that evidence, and the survivor is gone.
#[cfg(target_os = "linux")]
#[test]
fn bash_kill_signals_a_finished_group_whose_incomplete_listing_found_a_survivor() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let (task_id, survivor, pgid, finished) =
        finish_leaving_a_survivor(&registry, dir.path(), test_hooks::make_outsiders_unreadable);
    let _reap = ReapGroup(pgid);
    let members = finished.live_descendants.expect("the survivor was found");
    assert_eq!(
        members
            .iter()
            .map(|member| member.pid as i32)
            .collect::<Vec<_>>(),
        vec![survivor]
    );

    let killed = registry.kill(&task_id, SESSION).unwrap();

    assert!(
        killed.kill_signaled,
        "bash_kill must signal a group whose recorded survivor still runs in it"
    );
    wait_for_exit(survivor, "bash_kill left the survivor running");
}

/// The same, but the listing could see no member at all and the group's
/// leader has exited, so nothing shows that the group still answering under
/// the task's number is the task's own. `bash_kill` leaves it alone and the
/// record keeps saying the listing was incomplete.
#[test]
fn bash_kill_leaves_a_group_alone_without_evidence_it_is_the_tasks() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let (task_id, survivor, pgid, finished) =
        finish_leaving_a_survivor(&registry, dir.path(), test_hooks::hide_members);
    let _reap = ReapGroup(pgid);
    assert_eq!(finished.live_descendants, None);

    let killed = registry.kill(&task_id, SESSION).unwrap();

    assert!(!killed.kill_signaled, "no evidence, so no signal");
    assert_eq!(killed.live_descendants, None);
    assert_eq!(
        killed.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    assert!(!process_exited(survivor));
}

/// A finished task whose saved group number now belongs to a live group,
/// written as AFT records it. `leader_start` is the start time recorded for the
/// task's leader and `members` the identities its last check recorded.
fn finished_task_on_group(
    registry: &BgTaskRegistry,
    storage: &Path,
    pgid: i32,
    leader_start: Option<u64>,
    members: Vec<ProcessIdentity>,
) -> String {
    let paths =
        crate::bash_background::persistence::task_paths(storage, SESSION, &random_slug()).unwrap();
    let mut metadata = PersistedTask::starting(
        paths.task_id.clone(),
        SESSION.into(),
        "sleep 30".into(),
        storage.into(),
        Some(storage.into()),
        None,
        true,
        false,
    );
    metadata.mark_running(pgid as u32, pgid);
    metadata.child_start_time_ms = leader_start;
    // A record of only the epoch start: the native birth `mark_running` read
    // belongs to whatever process now holds the pid, not the task's leader.
    metadata.child_native_birth = None;
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.live_descendants = (!members.is_empty()).then(|| {
        members
            .iter()
            .map(|identity| LiveDescendant {
                pid: identity.pid,
                comm: "sleep".into(),
                argv0: "sleep".into(),
                user: None,
                command: None,
            })
            .collect()
    });
    metadata.live_descendants_unavailable = Some(LiveDescendantsUnavailable::ListingIncomplete);
    metadata.group_member_identities = members;
    crate::bash_background::persistence::write_task(&paths.json, &metadata).unwrap();
    let task_id = metadata.task_id.clone();
    registry
        .insert_rehydrated_task(metadata, paths, true)
        .unwrap();
    task_id
}

/// A process in a new group of its own (its pid is the group number).
fn spawn_group_leader(command: &str) -> std::process::Child {
    let mut child = std::process::Command::new("sh");
    child.arg("-c").arg(command);
    crate::bash_background::process::start_new_session(&mut child);
    child.spawn().unwrap()
}

/// The system gave a finished task's group number to an unrelated group: a
/// process with that pid is running, but it started at a different time than
/// the task's recorded leader, and no recorded member is in it. `bash_kill`
/// must not signal it.
#[test]
fn bash_kill_does_not_signal_a_group_that_reused_the_tasks_number() {
    let registry = registry();
    let storage = tempfile::tempdir().unwrap();

    // The unrelated group's own leader is alive under the saved number.
    let mut leader = spawn_group_leader("exec sleep 30");
    let pgid = leader.id() as i32;
    let _reap_leader = ReapGroup(pgid);
    let started = ProcessIdentity::of(leader.id()).unwrap().started_at_ms;
    let task_id = finished_task_on_group(
        &registry,
        storage.path(),
        pgid,
        Some(started - 60_000),
        vec![],
    );
    let killed = registry.kill(&task_id, SESSION).unwrap();
    assert!(
        !killed.kill_signaled,
        "a reused group number must not be signalled"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        leader.try_wait().unwrap().is_none(),
        "the unrelated leader was signalled"
    );
    let _ = leader.kill();
    let _ = leader.wait();

    // The unrelated group's leader has exited and only its member remains;
    // the task recorded a member under that pid, but with another start time.
    let dir = tempfile::tempdir().unwrap();
    let member_file = dir.path().join("member.pid");
    let mut gone_leader =
        spawn_group_leader(&format!("sleep 30 & echo $! > {}", member_file.display()));
    let pgid = gone_leader.id() as i32;
    let _reap_member = ReapGroup(pgid);
    let _ = gone_leader.wait();
    wait_for_file(&member_file, "the unrelated member did not start");
    let member = std::fs::read_to_string(&member_file)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let real = ProcessIdentity::of(member).unwrap();
    let task_id = finished_task_on_group(
        &registry,
        storage.path(),
        pgid,
        None,
        vec![ProcessIdentity::from_epoch(
            member,
            real.started_at_ms - 60_000,
        )],
    );
    let killed = registry.kill(&task_id, SESSION).unwrap();
    assert!(
        !killed.kill_signaled,
        "a recorded survivor's pid alone is no evidence"
    );
    assert!(
        !process_exited(member as i32),
        "the unrelated member was signalled"
    );
}

/// The positive control for the case above: the process under the saved
/// number is the task's recorded leader (same start time), so `bash_kill`
/// signals the group even with no member listed.
#[test]
fn bash_kill_signals_a_finished_group_whose_recorded_leader_still_runs() {
    let registry = registry();
    let storage = tempfile::tempdir().unwrap();
    let mut leader = spawn_group_leader("exec sleep 30");
    let pgid = leader.id() as i32;
    let _reap = ReapGroup(pgid);
    let started = ProcessIdentity::of(leader.id()).unwrap().started_at_ms;
    let task_id = finished_task_on_group(&registry, storage.path(), pgid, Some(started), vec![]);

    let killed = registry.kill(&task_id, SESSION).unwrap();

    assert!(killed.kill_signaled);
    let deadline = Instant::now() + Duration::from_secs(15);
    while leader.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "bash_kill left the task's own leader running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A process the task recorded has left the group it was killed through. The
/// group kill cannot reach it, so the kill reply says how many such processes
/// AFT still sees.
#[test]
fn bash_kill_names_recorded_processes_running_outside_the_killed_group() {
    let registry = registry();
    let storage = tempfile::tempdir().unwrap();
    let mut leader = spawn_group_leader("exec sleep 30");
    let pgid = leader.id() as i32;
    let _reap = ReapGroup(pgid);
    let mut escaped = spawn_group_leader("exec sleep 30");
    let _reap_escaped = ReapGroup(escaped.id() as i32);
    let started = ProcessIdentity::of(leader.id()).unwrap().started_at_ms;
    let recorded = ProcessIdentity::of(escaped.id()).unwrap();
    let task_id = finished_task_on_group(
        &registry,
        storage.path(),
        pgid,
        Some(started),
        vec![recorded],
    );

    let killed = registry.kill(&task_id, SESSION).unwrap();
    let escaped_running = escaped.try_wait().unwrap().is_none();
    let _ = escaped.kill();
    let _ = escaped.wait();
    let _ = leader.wait();

    assert!(killed.kill_signaled);
    assert!(escaped_running, "the group kill reached another group");
    assert_eq!(
        killed.kill_state_warning.as_deref(),
        Some("The kill reached only the command's original process group; AFT still sees 1 process it recorded for this command running outside that group.")
    );
}

/// More survivors than the 16 the task shows. Once the shown ones have
/// exited, a member that was only counted ("+N more") is the one still
/// running in the group, and `bash_kill` must still recognise the group as the
/// task's and stop it: the display limit must not limit what AFT can stop.
#[test]
fn bash_kill_stops_a_survivor_that_was_only_counted_not_shown() {
    const SURVIVORS: usize = 20;
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(
        &registry,
        dir.path(),
        &format!(
            ": > pids; i=0; while [ $i -lt {SURVIVORS} ]; do sh -c 'trap \"\" TERM; echo $$ >> pids; exec sleep 30' & i=$((i + 1)); done; while [ $(wc -l < pids) -lt {SURVIVORS} ]; do sleep 0.01; done"
        ),
    );
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let deadline = Instant::now() + Duration::from_secs(15);
    let finished = loop {
        let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal() && snapshot.live_descendants_omitted > 0 {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "the task did not finish");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut pids = std::fs::read_to_string(dir.path().join("pids"))
        .unwrap()
        .lines()
        .map(|line| line.trim().parse::<i32>().unwrap())
        .collect::<Vec<_>>();
    pids.sort_unstable();
    let shown = finished
        .live_descendants
        .clone()
        .unwrap()
        .iter()
        .map(|member| member.pid as i32)
        .collect::<Vec<_>>();
    assert_eq!(shown, pids[..LIVE_DESCENDANT_CAP]);
    assert_eq!(
        finished.live_descendants_omitted,
        SURVIVORS - LIVE_DESCENDANT_CAP
    );
    // The end-of-run check samples the group again 0.3 s and 2 s after the
    // task ends. Let those finish, so the record under test is the one taken
    // while every survivor was running.
    std::thread::sleep(Duration::from_millis(3_000));

    let (shown, counted_only) = pids.split_at(LIVE_DESCENDANT_CAP);
    for pid in shown {
        unsafe {
            libc::kill(*pid, libc::SIGKILL);
        }
    }
    for pid in shown {
        wait_for_exit(*pid, "a shown survivor did not exit");
    }
    assert!(counted_only.iter().all(|pid| !process_exited(*pid)));

    let killed = registry.kill(&task_id, SESSION).unwrap();

    assert!(
        killed.kill_signaled,
        "bash_kill must recognise the group by a survivor that was only counted"
    );
    for pid in counted_only {
        wait_for_exit(*pid, "bash_kill left a counted survivor running");
    }
}

/// A task record holding the most a group check can store (every identity at
/// the cap, with its largest values, and the 16 shown members with names at
/// their cap) stays small.
#[test]
fn a_task_record_at_the_identity_cap_stays_bounded() {
    const MAX_RECORD_BYTES: usize = 160 * 1024;
    let storage = tempfile::tempdir().unwrap();
    let mut metadata = PersistedTask::starting(
        "bash-0123456789abcdef".into(),
        SESSION.into(),
        "x".into(),
        storage.path().into(),
        None,
        None,
        true,
        false,
    );
    let long_name = "n".repeat(crate::bash_background::process::LIVE_DESCENDANT_NAME_CAP);
    metadata.live_descendants = Some(
        (0..LIVE_DESCENDANT_CAP as u32)
            .map(|pid| LiveDescendant {
                pid: u32::MAX - pid,
                comm: long_name.clone(),
                argv0: long_name.clone(),
                user: Some(long_name.clone()),
                command: Some(format!("{long_name} …")),
            })
            .collect(),
    );
    metadata.live_descendants_omitted = usize::MAX;
    metadata.group_member_identities = (0..crate::bash_background::process::GROUP_IDENTITY_CAP
        as u32)
        .map(|offset| ProcessIdentity {
            pid: u32::MAX - offset,
            started_at_ms: u64::MAX,
            native_birth: Some(crate::process_identity::LinuxBirth {
                boot_id: "ffffffff-ffff-ffff-ffff-ffffffffffff".into(),
                start_ticks: u64::MAX,
            }),
        })
        .collect();
    metadata.group_member_identities_truncated = true;

    let bytes = serde_json::to_vec(&metadata).unwrap().len();
    eprintln!("task record at the identity cap: {bytes} bytes");
    assert!(
        bytes < MAX_RECORD_BYTES,
        "a task record at the identity cap is {bytes} bytes"
    );
    let round_trip: PersistedTask =
        serde_json::from_slice(&serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert_eq!(
        round_trip.group_member_identities.len(),
        crate::bash_background::process::GROUP_IDENTITY_CAP
    );
    assert!(round_trip.group_member_identities_truncated);
}

/// The incomplete-listing sentence is fixed text that was approved as
/// written; a change to it must be deliberate.
#[test]
fn incomplete_listing_note_is_the_approved_sentence() {
    assert_eq!(
        INCOMPLETE_LISTING_NOTE,
        "AFT could not read every process in the task's group, so others may also be running."
    );
}

/// Stage the race between a kill's post-kill group check and a marker
/// publisher. The kill is paused before its signal; meanwhile the task's own
/// exit marker appears and a watchdog-style poll publishes the terminal state,
/// then pauses before queuing its completion. The kill then signals (the group
/// SIGKILL reaches nobody, so the TERM-ignoring member survives), clears
/// `kill_in_flight`, marks sampling as started and pauses before listing the
/// group. The publisher is released into that window. `hold_sample` is the
/// longest the group listing stays paused after the publisher is released;
/// the pause ends early if the publisher finishes.
fn race_publisher_against_the_post_kill_sample(hold_sample: Duration) -> BgCompletion {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), TERM_IGNORING);
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let task = registry.task_for_test(&task_id).unwrap();
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);

    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let killer = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.kill(&task_id, SESSION))
    };
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();

    let (published_tx, published_rx) = crossbeam_channel::bounded(1);
    let (release_publisher, release_publisher_rx) = crossbeam_channel::bounded(1);
    TERMINAL_PUBLICATION_GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(
            task_id.clone(),
            KillSignalGate {
                reached: published_tx,
                release: release_publisher_rx,
            },
        );
    fs::write(&task.paths.exit, "0").unwrap();
    let publisher = {
        let registry = registry.clone();
        let task = Arc::clone(&task);
        std::thread::spawn(move || registry.poll_task(&task))
    };
    published_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(task.lock_state().unwrap().metadata.status.is_terminal());

    let (sample_reached, release_sample) = install_group_sample_gate_for_test(&task_id);
    release_kill.send(()).unwrap();
    sample_reached
        .recv_timeout(Duration::from_secs(15))
        .expect("the kill did not reach its post-kill group check");
    {
        let state = task.lock_state().unwrap();
        assert!(!state.kill_in_flight);
        assert!(state.descendant_sampling_started);
        assert_eq!(state.metadata.live_descendants, None, "nothing saved yet");
    }

    release_publisher.send(()).unwrap();
    let deadline = Instant::now() + hold_sample;
    while !publisher.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    release_sample.send(()).unwrap();
    publisher.join().unwrap().unwrap();
    killer.join().unwrap().unwrap();

    completion_for(&registry, &task_id)
}

/// The publisher reaches its completion while the kill's first check of the
/// group is still running. The single completion notice must still name the
/// process that survived the kill, not describe a group nobody checked.
#[test]
fn completion_waits_for_the_post_kill_sample_another_publisher_started() {
    let completion = race_publisher_against_the_post_kill_sample(Duration::from_millis(500));
    let members = completion
        .live_descendants
        .clone()
        .unwrap_or_else(|| panic!("the notice omits the survivor: {completion:?}"));
    assert_eq!(members.len(), 1, "{members:?}");
    let summary = completion.live_descendants_summary.unwrap_or_default();
    assert!(
        summary.starts_with("1 process survived the kill and is still running: pid "),
        "{summary}"
    );
}

/// The same race, but the kill's first check of the group does not finish
/// within the bounded wait. The notice must say AFT could not read every
/// process, not describe a clean kill.
#[test]
fn completion_reports_an_incomplete_listing_when_the_post_kill_sample_does_not_finish() {
    let completion = race_publisher_against_the_post_kill_sample(Duration::from_secs(20));
    assert_eq!(completion.live_descendants, None, "{completion:?}");
    assert_eq!(
        completion.live_descendants_unavailable,
        Some(LiveDescendantsUnavailable::ListingIncomplete)
    );
    assert_eq!(
        completion.live_descendants_summary.as_deref(),
        Some(INCOMPLETE_LISTING_NOTE)
    );
}

/// A pseudoterminal task's group is checked after AFT kills it, which it was
/// not before: a TERM-ignoring survivor is named, not left unreported.
#[test]
fn pty_kill_names_a_survivor_the_group_kill_could_not_reach() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "/bin/sh -c \"(trap '' TERM HUP; touch ready; exec sleep 30) & wait\"",
            SESSION.to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);

    registry.kill(&task_id, SESSION).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let snapshot = loop {
        let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal() && snapshot.live_descendants.is_some() {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the killed PTY task was never checked: {:?} {:?}",
            snapshot.info.status,
            snapshot.live_descendants_unavailable
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let summary = snapshot.live_descendants_summary.unwrap_or_default();
    assert!(
        summary.starts_with("1 process survived the kill and is still running: pid "),
        "{summary}"
    );
}

/// A survivor's arguments can hold a credential: the expanded value of a
/// secret-named variable, or one read from a file that no pattern can
/// recognise. Neither may reach the task record, the status reply or the
/// completion notice; the survivor is still reported, by its executable name.
#[test]
fn a_survivors_arguments_never_reach_the_record_status_or_notice() {
    const ENV_SECRET: &str = "env-secret-7f3a9c41d2";
    const LITERAL_SECRET: &str = "literal-secret-5b8e2d60aa";
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pw"), LITERAL_SECRET).unwrap();
    let task_id = spawn_for_kill_with_env(
        &registry,
        dir.path(),
        "exec sh -c 'trap \"\" TERM; touch ready; while :; do sleep 1; done' worker --token \"$DEPLOY_TOKEN\" --password=\"$(cat pw)\"",
        HashMap::from([("DEPLOY_TOKEN".to_string(), ENV_SECRET.to_string())]),
    );
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    test_hooks::deny_sigkill(pgid);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
    let completion = completion_for(&registry, &task_id);
    let record =
        std::fs::read_to_string(&registry.task_for_test(&task_id).unwrap().paths.json).unwrap();

    let members = snapshot
        .live_descendants
        .clone()
        .expect("the group was checked");
    let worker = members
        .iter()
        .find(|member| member.argv0 == "sh")
        .unwrap_or_else(|| panic!("the survivor must still be reported: {members:?}"));
    // `comm` is the executable's own name: `sh` on Linux, `bash` on macOS.
    let shown = format!("{} …", worker.comm);
    assert_eq!(worker.command.as_deref(), Some(shown.as_str()));
    let surfaces = [
        ("task record", record),
        ("status", serde_json::to_string(&snapshot).unwrap()),
        ("completion", serde_json::to_string(&completion).unwrap()),
        (
            "summary",
            snapshot
                .live_descendants_summary
                .clone()
                .unwrap_or_default(),
        ),
    ];
    for (surface, text) in &surfaces {
        for secret in [ENV_SECRET, LITERAL_SECRET] {
            assert!(
                !text.contains(secret),
                "{surface} carries a survivor's argument {secret}: {text}"
            );
        }
    }
    let summary = snapshot.live_descendants_summary.unwrap_or_default();
    assert!(summary.contains(&format!(", `{shown}`")), "{summary}");
}

#[test]
fn kill_survivors_line_names_the_first_three_and_counts_the_rest() {
    let member = |pid: u32, user: Option<&str>, command: Option<&str>| LiveDescendant {
        pid,
        comm: "sleep".into(),
        argv0: "sleep".into(),
        user: user.map(str::to_string),
        command: command.map(str::to_string),
    };
    assert_eq!(
        kill_survivors_line(&[member(3084, Some("root"), Some("sleep 30"))], 0),
        "1 process survived the kill and is still running: pid 3084, user root, `sleep 30`. AFT cannot signal processes owned by another user."
    );
    let members = [
        member(1, Some("root"), Some("a")),
        member(2, None, None),
        member(3, Some("root"), Some("c")),
        member(4, Some("root"), Some("d")),
    ];
    assert_eq!(
        kill_survivors_line(&members, 2),
        "6 processes survived the kill and are still running: pid 1, user root, `a`; pid 2, user unknown, `sleep`; pid 3, user root, `c`; +3 more. AFT cannot signal processes owned by another user."
    );
}

/// A real root-owned survivor started through `sudo`. The test needs a way to
/// run a command as root without a password, named by `AFT_TEST_ROOT_PREFIX`
/// (for example `sudo -n`), and is skipped without it: the build server runs
/// jobs with "no new privileges", so sudo cannot work there.
#[test]
fn timeout_kill_reports_a_root_owned_survivor_through_sudo() {
    let Some(prefix) = std::env::var("AFT_TEST_ROOT_PREFIX")
        .ok()
        .filter(|prefix| !prefix.trim().is_empty())
    else {
        eprintln!("skipped: AFT_TEST_ROOT_PREFIX is not set");
        return;
    };
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let ready = dir.path().join("ready");
    let command = format!(
        "{prefix} bash -c \"trap 'echo TRAP_RAN >> {marker}' EXIT; touch {ready}; sleep 30\"",
        marker = marker.display(),
        ready = ready.display(),
    );
    let task_id = spawn_for_kill(&registry, dir.path(), &command);
    wait_for_file(&ready, "the root command did not start");
    let pgid = task_pgid(&registry, &task_id);

    registry.kill_for_timeout(&task_id, SESSION).unwrap();
    let snapshot = registry.status(&task_id, SESSION, None, None, 0).unwrap();
    let completion = completion_for(&registry, &task_id);
    let survivors_after = live_process_group_members(pgid);

    // Try to kill the root processes before asserting, so a red run does not
    // leave them behind.
    let _ = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{prefix} kill -KILL -- -{pgid}"))
        .status();

    eprintln!(
        "status={:?} exit={:?} live_descendants={:?} summary={:?} still_running={:?}",
        snapshot.info.status,
        snapshot.exit_code,
        snapshot.live_descendants,
        snapshot.live_descendants_summary,
        survivors_after,
    );
    assert!(
        survivors_after
            .as_ref()
            .is_ok_and(|listing| !listing.members.is_empty()),
        "the repro needs a member that survives the kill"
    );
    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    let members = snapshot
        .live_descendants
        .as_ref()
        .expect("a completed check of the group must not report null");
    let sleep = members
        .iter()
        .find(|member| member.comm == "sleep")
        .expect("the surviving root sleep was not reported");
    assert_eq!(sleep.user.as_deref(), Some("root"));
    assert_eq!(sleep.command.as_deref(), Some("sleep …"));
    let summary = snapshot.live_descendants_summary.unwrap_or_default();
    assert!(
        summary.contains(" survived the kill and ")
            && summary.contains(&format!("pid {}, user root, `sleep …`", sleep.pid))
            && summary.ends_with("AFT cannot signal processes owned by another user."),
        "{summary}"
    );
    assert_eq!(
        completion.live_descendants_summary.as_deref(),
        Some(summary.as_str())
    );
}

/// A PTY kill hangs up the leader first. The leader exits and its waiter
/// reaps it right away, so the group must be proven before the hangup: a
/// child that ignores SIGHUP is still stopped by the group kill.
#[test]
fn pty_kill_stops_a_child_that_ignores_the_hangup() {
    for round in 0..3 {
        let registry = registry();
        let dir = tempfile::tempdir().unwrap();
        let task_id = registry
            .spawn_pty(
                SpawnPlan::Unsandboxed,
                "/bin/sh -c \"(trap '' HUP; touch ready; exec sleep 300) & wait\"",
                SESSION.to_string(),
                dir.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                dir.path().to_path_buf(),
                10,
                true,
                false,
                Some(dir.path().to_path_buf()),
                24,
                80,
            )
            .unwrap();
        wait_for_file(&dir.path().join("ready"), "the command did not start");
        let pgid = task_pgid(&registry, &task_id);
        let _reap = ReapGroup(pgid);

        let killed = registry.kill(&task_id, SESSION).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !crate::bash_background::process::group_exited(pgid) {
            assert!(
                Instant::now() < deadline,
                "round {round}: the hangup-ignoring child survived the kill: {:?}",
                killed.kill_state_warning
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(killed.kill_state_warning, None, "round {round}");
    }
}

/// A live kill that could send nothing while the command still had processes
/// does not report a normal kill: the task ends fate unknown, and the reason
/// reaches its status and its completion as well as the kill reply.
#[test]
fn live_kill_that_sent_nothing_records_fate_unknown() {
    let (registry, _dir, task_id, killed) =
        kill_without_group_proof(|registry, task_id| registry.kill(task_id, SESSION).unwrap());
    let note = super::verified_kill::NOTHING_SENT_NOTE;
    assert_eq!(killed.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(killed.kill_state_warning.as_deref(), Some(note));
    let status = registry.status(&task_id, SESSION, None, None, 0).unwrap();
    assert_eq!(status.info.status_reason.as_deref(), Some(note));
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.status, BgTaskStatus::FateUnknown);
    assert_eq!(completion.status_reason.as_deref(), Some(note));
}

#[test]
fn unconfirmed_local_person_stop_explains_why_the_command_may_still_run() {
    let (registry, _dir, task_id, stopped) =
        kill_without_group_proof(BgTaskRegistry::stop_by_person);
    assert_eq!(stopped, Some(ShellStop::Unconfirmed));
    let note = super::verified_kill::NOTHING_SENT_NOTE;
    let status = registry.status(&task_id, SESSION, None, None, 0).unwrap();
    let completion = completion_for(&registry, &task_id);
    let notice = crate::bash_background::notice_text::completion(
        &serde_json::to_value(&completion).unwrap(),
    );

    assert_eq!(status.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(
        status.info.status_reason.as_deref(),
        Some(STOPPED_BY_PERSON_REASON)
    );
    assert_eq!(completion.status, BgTaskStatus::FateUnknown);
    assert!(
        status.output_preview.lines().any(|line| line == note)
            && notice.lines().any(|line| line.trim_start() == note),
        "status preview: {:?}\nnotice: {notice}",
        status.output_preview
    );
    assert!(notice.contains("[stopped by the person]"), "{notice}");
    assert!(!notice.contains(STOPPED_BY_PERSON_REASON), "{notice}");
}

fn kill_without_group_proof<T: Send + 'static>(
    stop: impl FnOnce(&BgTaskRegistry, &str) -> T + Send + 'static,
) -> (BgTaskRegistry, tempfile::TempDir, String, T) {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), "touch ready; sleep 30");
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let killer = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || stop(&registry, &task_id))
    };
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();
    // The wrapper dies and is reaped before any signal. Its shell and sleep
    // remain in the group, but nothing recorded for the task proves it.
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::waitpid(pgid, std::ptr::null_mut(), 0);
    }
    release_kill.send(()).unwrap();
    let outcome = killer.join().unwrap();
    assert!(
        !crate::bash_background::process::group_exited(pgid),
        "the kill was expected to send nothing"
    );
    (registry, dir, task_id, outcome)
}

/// Listing a process group can be slow (on macOS it reads every member's
/// record), and status must never wait on it: a PTY kill lists its group
/// without holding the task's state lock.
#[test]
fn pty_kill_lists_its_group_without_holding_the_task_lock() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "/bin/sh -c \"touch ready; exec sleep 300\"",
            SESSION.to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let task = registry.task_for_test(&task_id).unwrap();
    let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let under_lock = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observer = {
        let (task, listings, under_lock) = (task.clone(), listings.clone(), under_lock.clone());
        move || {
            listings.fetch_add(1, Ordering::SeqCst);
            if task.state.try_lock().is_err() {
                under_lock.store(true, Ordering::SeqCst);
            }
        }
    };
    test_hooks::with_listing_observer(observer, || registry.kill(&task_id, SESSION).unwrap());
    assert!(
        listings.load(Ordering::SeqCst) > 0,
        "the kill never listed its group"
    );
    assert!(
        !under_lock.load(Ordering::SeqCst),
        "the group was listed while the task's state lock was held"
    );
}

/// A second kill while one is in flight must not publish its own outcome:
/// here the first kill can send nothing, so the command's fate is unknown,
/// and a `killed` marker seen by the second kill must not turn that into a
/// plain kill.
#[test]
fn a_second_kill_waits_for_the_kill_in_flight() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), "touch ready; sleep 30");
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let task = registry.task_for_test(&task_id).unwrap();
    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let kill = |registry: &BgTaskRegistry| {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.kill(&task_id, SESSION))
    };
    let first = kill(&registry);
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();
    // Nothing recorded for the task proves its group once the wrapper is gone.
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::waitpid(pgid, std::ptr::null_mut(), 0);
    }
    task.lock_state()
        .unwrap()
        .io_handles
        .as_mut()
        .unwrap()
        .write(TaskArtifact::Exit, b"killed")
        .unwrap();
    let second = kill(&registry);
    std::thread::sleep(Duration::from_millis(300));
    release_kill.send(()).unwrap();
    let first = first.join().unwrap().unwrap();
    let second = second.join().unwrap().unwrap();

    assert_eq!(first.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(second.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(
        completion_for(&registry, &task_id).status,
        BgTaskStatus::FateUnknown
    );
}

/// SIGTERM was sent, but a process the group gained afterwards ignores it,
/// and nothing recorded proves the group when SIGKILL is due. The kill is not
/// confirmed: the task ends fate unknown with the withheld-kill note, in its
/// status and completion as well as the reply.
#[test]
fn a_withheld_sigkill_records_fate_unknown() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("survivor.sh"),
        "trap 'sh -c \"trap \\\"\\\" TERM; exec sleep 30\" & exit 0' TERM\ntouch ready\nwhile :; do sleep 0.2; done\n",
    )
    .unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), "sh ./survivor.sh");
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let task = registry.task_for_test(&task_id).unwrap();
    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let killer = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.kill(&task_id, SESSION))
    };
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();
    // The members a status check recorded prove the group at SIGTERM; the
    // wrapper, which would pin the group number, is gone.
    let members = crate::bash_background::process::process_group_identities(pgid).unwrap();
    task.lock_state().unwrap().metadata.group_member_identities = members;
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::waitpid(pgid, std::ptr::null_mut(), 0);
    }
    release_kill.send(()).unwrap();
    let killed = killer.join().unwrap().unwrap();
    let survived = !crate::bash_background::process::group_exited(pgid);

    let note = super::verified_kill::KILL_WITHHELD_NOTE;
    assert!(
        survived,
        "the late TERM-ignoring child was expected to survive"
    );
    assert_eq!(killed.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(killed.kill_state_warning.as_deref(), Some(note));
    let completion = completion_for(&registry, &task_id);
    assert_eq!(completion.status, BgTaskStatus::FateUnknown);
    assert_eq!(completion.status_reason.as_deref(), Some(note));
}

/// A kill that sends nothing never committed to an outcome, so the
/// command's own exit code, reported after the kill decided, wins.
#[test]
fn a_natural_exit_wins_over_a_kill_that_sent_nothing() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_for_kill(&registry, dir.path(), "touch ready; sleep 30");
    wait_for_file(&dir.path().join("ready"), "the command did not start");
    let pgid = task_pgid(&registry, &task_id);
    let _reap = ReapGroup(pgid);
    let task = registry.task_for_test(&task_id).unwrap();
    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let (signalled, release_signalled) =
        install_kill_signal_gate_for_test(&format!("{task_id}:signalled"));
    let killer = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.kill(&task_id, SESSION))
    };
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
        libc::waitpid(pgid, std::ptr::null_mut(), 0);
    }
    release_kill.send(()).unwrap();
    signalled.recv_timeout(Duration::from_secs(30)).unwrap();
    task.lock_state()
        .unwrap()
        .io_handles
        .as_mut()
        .unwrap()
        .write(TaskArtifact::Exit, b"0")
        .unwrap();
    release_signalled.send(()).unwrap();
    let killed = killer.join().unwrap().unwrap();

    assert_eq!(killed.info.status, BgTaskStatus::Completed);
    assert_eq!(killed.exit_code, Some(0));
    assert_eq!(
        completion_for(&registry, &task_id).status,
        BgTaskStatus::Completed
    );
}

/// Wait for a PTY task to publish its outcome.
fn wait_for_terminal(registry: &BgTaskRegistry, task_id: &str) -> BgTaskSnapshot {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry.status(task_id, SESSION, None, None, 0).unwrap();
        if snapshot.info.status.is_terminal() {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the task never finished: {:?}",
            snapshot.info.status
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_pty_for_kill(registry: &BgTaskRegistry, dir: &Path, command: &str) -> String {
    registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            command,
            SESSION.to_string(),
            dir.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.to_path_buf(),
            10,
            true,
            false,
            Some(dir.to_path_buf()),
            24,
            80,
        )
        .unwrap()
}

/// A command that handles SIGHUP and SIGTERM by exiting with a code is
/// still stopped by the kill: once the kill has signalled it, the exit it
/// reports is the kill's. A kill stays killed and a timeout stays timed out,
/// with its reason, whatever code the command chose.
#[test]
fn pty_kill_and_timeout_keep_their_outcome_when_the_command_handles_the_signal() {
    for exit in [0, 143] {
        for timeout in [false, true] {
            let registry = registry();
            let dir = tempfile::tempdir().unwrap();
            let task_id = spawn_pty_for_kill(
                &registry,
                dir.path(),
                &format!("trap 'exit {exit}' HUP TERM; touch ready; while :; do sleep 0.1; done"),
            );
            wait_for_file(&dir.path().join("ready"), "the command did not start");
            let _reap = ReapGroup(task_pgid(&registry, &task_id));
            if timeout {
                registry.kill_for_timeout(&task_id, SESSION).unwrap();
            } else {
                registry.kill(&task_id, SESSION).unwrap();
            }
            let snapshot = wait_for_terminal(&registry, &task_id);
            let expected = if timeout {
                BgTaskStatus::TimedOut
            } else {
                BgTaskStatus::Killed
            };
            let case = format!("exit {exit} timeout={timeout}");
            assert_eq!(snapshot.info.status, expected, "{case}");
            if timeout {
                assert!(
                    snapshot
                        .info
                        .status_reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains("(exit 124)")),
                    "{case}: {:?}",
                    snapshot.info.status_reason
                );
            }
            assert_eq!(
                completion_for(&registry, &task_id).status,
                expected,
                "{case}"
            );
        }
    }
}

/// A command that exits on its own before the kill sends anything keeps its
/// own exit code.
#[test]
fn pty_command_that_exits_before_any_signal_keeps_its_code() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_pty_for_kill(&registry, dir.path(), "exit 3");
    let exit = registry.task_for_test(&task_id).unwrap().paths.exit.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read_to_string(&exit).unwrap_or_default() != "3" {
        assert!(Instant::now() < deadline, "the command never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    registry.kill(&task_id, SESSION).unwrap();
    let snapshot = wait_for_terminal(&registry, &task_id);
    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(3));
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_composition_background_pty_kill_and_per_call_socket() {
    use crate::sandbox_spawn::bwrap_composition_fixture::Fixture;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let root = tempfile::tempdir().unwrap();
    let Some(fixture) = Fixture::new(root.path()) else {
        return;
    };
    let listener = UnixListener::bind(fixture.scratch.join("call.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let command = format!(
        "{}\n{}",
        fixture.oracle(),
        r#"
        printf 'terminal-size='; stty size || exit 81
        touch pty-ready
        IFS= read -r line || exit 82
        printf 'payload-received:%s\n' "$line"
        /usr/bin/python3 -I -B -c '
import socket
with socket.socket(socket.AF_UNIX) as call:
    call.settimeout(5)
    call.connect("fixture-private/scratch/call.sock")
    call.sendall(b"call-request")
    call.shutdown(socket.SHUT_WR)
    assert call.recv(64) == b"call-response"
' || exit 83
        printf 'socket-transaction-completed\n'
        trap '' TERM
        sleep 60 &
        printf '%s %s\n' "$$" "$!" > task-children.tmp
        mv task-children.tmp task-children
        wait
    "#
    );
    let registry = registry();
    let task = registry
        .spawn_pty(
            fixture.plan(),
            &command,
            SESSION.to_string(),
            fixture.root.clone(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            fixture.root.clone(),
            10,
            true,
            false,
            Some(fixture.root.clone()),
            24,
            80,
        )
        .unwrap();
    let pgid = task_pgid(&registry, &task);
    let _reap = ReapGroup(pgid);
    wait_for_file(
        &fixture.root.join("pty-ready"),
        "sandboxed PTY did not reach the input gate",
    );
    let input = b"from-engine\n";
    assert_eq!(
        registry.write_pty(&task, SESSION, input).unwrap(),
        input.len()
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "sandboxed PTY did not connect to the per-call socket"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("per-call socket accept: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = Vec::new();
    stream.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"call-request");
    stream.write_all(b"call-response").unwrap();
    drop(stream);
    let children = fixture.root.join("task-children");
    wait_for_file(&children, "sandboxed task did not start its child");
    let contents = std::fs::read_to_string(children).unwrap();
    let pids = contents
        .split_whitespace()
        .map(|s| s.parse::<i32>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(pids.len(), 2);
    let live = live_process_group_members(pgid).unwrap();
    assert!(pids
        .iter()
        .all(|pid| live.members.iter().any(|member| member.pid == *pid as u32)));
    registry.kill(&task, SESSION).unwrap();
    for pid in pids {
        wait_for_exit(pid, "task process or its child survived bash_kill");
    }
    let snapshot = registry.status(&task, SESSION, None, None, 0).unwrap();
    assert_eq!(snapshot.info.mode, BgMode::Pty);
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    let transcript = std::fs::read_to_string(snapshot.output_path.unwrap()).unwrap();
    fixture.assert_report(&transcript);
    for expected in [
        "terminal-size=24 80",
        "payload-received:from-engine",
        "socket-transaction-completed",
    ] {
        assert!(
            transcript.contains(expected),
            "missing {expected}: {transcript}"
        );
    }
}

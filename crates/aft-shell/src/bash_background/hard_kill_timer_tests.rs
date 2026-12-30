//! A task's hard kill fires at its deadline from the process's hard-kill
//! timer, without waiting for a watchdog pass to reach its own check.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::registry::BgTaskRegistry;
use super::{hard_kill_timer, BgTaskStatus, HardKill};
use crate::sandbox_spawn::SpawnPlan;

fn spawn(
    registry: &BgTaskRegistry,
    dir: &std::path::Path,
    command: &str,
    limit: Duration,
) -> String {
    registry
        .spawn(
            SpawnPlan::Unsandboxed,
            command,
            "session".into(),
            dir.into(),
            HashMap::new(),
            HardKill::After(limit),
            None,
            dir.into(),
            1,
            true,
            false,
            Some(dir.into()),
        )
        .unwrap()
}

fn wait_terminal(registry: &BgTaskRegistry, id: &str) -> BgTaskStatus {
    let task = registry.task(id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !task.is_terminal() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = task.lock_state().unwrap().metadata.status.clone();
    if !status.is_terminal() {
        let _ = registry.kill(id, "session");
    }
    status
}

/// The watchdog checks hard kills only on its periodic pass, on one thread
/// shared by every project. When that pass is late, a command that ends on
/// its own before its kill is reported as finished normally: a `timeout` of
/// 200 ms once let `sleep 2` run to completion on a loaded CI machine. Here
/// the watchdog's passes skip the check entirely, so only the timer can stop
/// the command in time.
#[test]
fn hard_kill_fires_at_its_deadline_while_watchdog_passes_skip_the_check() {
    let registry = BgTaskRegistry::default();
    let _stalled = super::watchdog::stall_timeout_checks_for_test(&registry);
    let dir = tempfile::tempdir().unwrap();
    let id = spawn(
        &registry,
        dir.path(),
        "sleep 2; printf 'too-late\\n'",
        Duration::from_millis(200),
    );
    assert_eq!(
        wait_terminal(&registry, &id),
        BgTaskStatus::TimedOut,
        "the command outlived its 200 ms hard kill"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn program_door_queue_pauses_and_rearms_the_background_timeout() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let id = spawn(&registry, dir.path(), "sleep 30", Duration::from_secs(10));
    let task = registry.task(&id).unwrap();
    let card = registry
        .open_program_door_wait(task.clone(), "vercel deploy")
        .unwrap();
    let frozen = registry.hard_kill_remaining(&id, "session").unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(registry.hard_kill_remaining(&id, "session"), Some(frozen));
    assert_eq!(
        registry.program_door_wait(&id, "session").unwrap().line,
        "Waiting for the person to allow `vercel deploy`."
    );
    // Make the limit due while the card is open. Neither timeout path may
    // schedule a kill until the pause guard restores the elapsed clock.
    task.lock_state().unwrap().metadata.timeout_ms = Some(0);
    assert!(!super::watchdog::check_and_schedule_timeout_kill(
        &registry,
        &task,
        super::registry::BgTask::time_used
    ));
    hard_kill_timer::arm_now_for_test(&registry, &task);
    let until = Instant::now() + Duration::from_secs(2);
    while hard_kill_timer::is_armed_for_test(&task) {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!task.is_terminal());
    drop(card);
    assert!(registry.program_door_wait(&id, "session").is_none());
    assert_eq!(wait_terminal(&registry, &id), BgTaskStatus::TimedOut);
}

/// A full kill queue must not consume the task's only deadline. Once the
/// next attempt can use the queue, the timer still schedules the timeout kill.
#[test]
fn hard_kill_retries_when_the_timeout_kill_queue_is_full() {
    let registry = BgTaskRegistry::default();
    let _stalled = super::watchdog::stall_timeout_checks_for_test(&registry);
    let dir = tempfile::tempdir().unwrap();
    let id = spawn(
        &registry,
        dir.path(),
        "sleep 2; printf 'too-late\\n'",
        Duration::from_secs(60),
    );
    let task = registry.task(&id).unwrap();
    let full = super::watchdog::fill_timeout_kill_queue_once_for_test(&id);
    // Start with a distant initial deadline, then make this task due on demand
    // so the one-shot full-queue hook is installed before the timer fires.
    task.lock_state().unwrap().metadata.timeout_ms = Some(1);
    std::thread::sleep(Duration::from_millis(2));
    hard_kill_timer::arm_now_for_test(&registry, &task);

    let status = wait_terminal(&registry, &id);
    assert!(full.was_used(), "the full-queue attempt was not exercised");
    assert_eq!(
        status,
        BgTaskStatus::TimedOut,
        "a full kill queue dropped the hard kill instead of retrying it"
    );
}

#[test]
fn extend_timeout_rearms_the_unwatched_hard_kill_timer() {
    let registry = BgTaskRegistry::default();
    let _stalled = super::watchdog::stall_timeout_checks_for_test(&registry);
    let dir = tempfile::tempdir().unwrap();
    let id = spawn(&registry, dir.path(), "sleep 30", Duration::from_secs(60));
    let task = registry.task(&id).unwrap();
    let extra = std::num::NonZeroU64::new(60_000).unwrap();
    assert_eq!(
        registry.extend_hard_kill(&id, "session", extra, &[None]),
        Ok(120_000)
    );

    // Force the timer to wake as if its old deadline arrived. With the
    // watchdog check disabled, only the timer can rearm the new deadline.
    hard_kill_timer::arm_now_for_test(&registry, &task);
    let stop = Instant::now() + Duration::from_secs(10);
    let rearmed = loop {
        if let Some(remaining) = hard_kill_timer::armed_remaining_for_test(&task) {
            if remaining > Duration::from_secs(60) {
                break Some(remaining);
            }
        }
        if task.is_terminal() || Instant::now() >= stop {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = registry.kill(&id, "session");
    assert!(matches!(rearmed, Some(remaining) if remaining <= Duration::from_secs(120)));
}

/// A finished task leaves the timer when the watchdog stops watching it, so
/// tasks with long limits do not stay queued after they end.
#[test]
fn a_finished_task_leaves_the_hard_kill_timer() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let id = spawn(&registry, dir.path(), "true", Duration::from_secs(600));
    let task = registry.task(&id).unwrap();
    assert!(hard_kill_timer::is_armed_for_test(&task) || task.is_terminal());
    assert_eq!(wait_terminal(&registry, &id), BgTaskStatus::Completed);
    let deadline = Instant::now() + Duration::from_secs(10);
    while hard_kill_timer::is_armed_for_test(&task) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !hard_kill_timer::is_armed_for_test(&task),
        "a finished task kept its hard-kill deadline"
    );
}

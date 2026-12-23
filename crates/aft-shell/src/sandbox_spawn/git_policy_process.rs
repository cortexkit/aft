use crate::process_spawn::CommandExt as _;
use std::path::Path;
use std::sync::atomic::Ordering;

#[cfg(test)]
use super::GIT_POLICY_BENCH_OLD;
use super::GIT_POLICY_COUNTERS;
#[cfg(any(test, feature = "test-support"))]
use super::{with_git_policy_test_state, GIT_POLICY_SPAWNS};

/// A shell start holds its checkout's writer lane while it asks Git. Every
/// caller refuses the start or skips a cache when Git gives no answer, so the
/// limit ends the wait without loosening the policy.
const GIT_POLICY_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) fn git_policy_output(
    project_root: &Path,
    args: &[&str],
) -> std::io::Result<std::process::Output> {
    #[cfg(any(test, feature = "test-support"))]
    {
        GIT_POLICY_SPAWNS.fetch_add(1, Ordering::SeqCst);
        let delay = with_git_policy_test_state(project_root, |state| {
            state.calls += 1;
            state.delay_ms
        })
        .unwrap_or(0);
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
    let command = crate::effective_path::new_command("git");
    #[cfg(any(test, feature = "test-support"))]
    let mut command = command;
    #[cfg(test)]
    if GIT_POLICY_BENCH_OLD.with(|value| value.get()) {
        command.env("PATH", crate::effective_path::effective_path());
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(environment) =
            with_git_policy_test_state(project_root, |state| state.environment.clone())
        {
            for (key, _) in
                std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("GIT_"))
            {
                command.env_remove(key);
            }
            command.envs(environment.iter().cloned());
        }
    }
    #[cfg(test)]
    let mut command = if GIT_POLICY_BENCH_OLD.with(|value| value.get()) {
        command.build_unresolved()
    } else {
        command.build()
    };
    #[cfg(not(test))]
    let mut command = command.build();
    let child = command
        .arg("-C")
        .arg(project_root)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn_locked()?;
    GIT_POLICY_COUNTERS[3].fetch_add(1, Ordering::Relaxed);
    crate::bash_background::profile_steps::note_git_helper_spawned();
    #[cfg(feature = "test-support")]
    if let Some(checkpoint) = NEXT_GIT_SPAWN_CHECKPOINT.take() {
        checkpoint();
    }
    aft_base::git_probe::output_within(child, GIT_POLICY_LIMIT)
}

#[cfg(feature = "test-support")]
thread_local! {
    static NEXT_GIT_SPAWN_CHECKPOINT: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "test-support")]
pub fn with_next_git_spawn_checkpoint<R>(checkpoint: fn(), run: impl FnOnce() -> R) -> R {
    struct Restore(Option<fn()>);
    impl Drop for Restore {
        fn drop(&mut self) {
            NEXT_GIT_SPAWN_CHECKPOINT.set(self.0);
        }
    }
    let _restore = Restore(NEXT_GIT_SPAWN_CHECKPOINT.replace(Some(checkpoint)));
    run()
}

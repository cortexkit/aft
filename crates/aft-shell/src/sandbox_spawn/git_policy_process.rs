use super::*;
use crate::process_spawn::CommandExt as _;

pub(super) fn git_policy_output(
    project_root: &Path,
    args: &[&str],
) -> std::io::Result<std::process::Output> {
    #[cfg(any(test, feature = "test-support"))]
    {
        GIT_POLICY_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let delay = with_git_policy_test_state(project_root, |state| {
            state.calls += 1;
            state.delay_ms
        })
        .unwrap_or(0);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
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
    GIT_POLICY_COUNTERS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    child.wait_with_output()
}

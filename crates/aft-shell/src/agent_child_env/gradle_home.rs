use crate::config::SandboxMode;
use crate::sandbox_profile::SandboxProfile;
use crate::sandbox_spawn::proxy_variables::{self, LocalNetwork};
use crate::sandbox_spawn::{sandboxed_child_environment, ChildEnvironment};
use std::path::{Path, PathBuf};

pub(crate) const GRADLE_USER_HOME: &str = "GRADLE_USER_HOME";

pub(crate) fn launcher_environment(
    overrides: &std::collections::HashMap<String, String>,
    profile: &SandboxProfile,
) -> ChildEnvironment {
    let mut environment = sandboxed_child_environment(overrides, &profile.temp_dir);
    let local_network = if cfg!(windows) {
        LocalNetwork::Closed
    } else {
        LocalNetwork::Open
    };
    proxy_variables::add(&mut environment, overrides, local_network);
    if cfg!(unix) && profile.mode == SandboxMode::Strict {
        use_task_gradle_home(&mut environment, &profile.temp_dir);
    }
    environment
}

/// Let Gradle create its daemon registry, native libraries and other runtime
/// files in task scratch rather than in the operator's Gradle home.
pub(crate) fn use_task_gradle_home(environment: &mut ChildEnvironment, task_temp: &Path) {
    #[cfg(windows)]
    environment.retain(|key, _| {
        !key.to_str()
            .is_some_and(|key| key.eq_ignore_ascii_case(GRADLE_USER_HOME))
    });
    environment.insert(
        GRADLE_USER_HOME.into(),
        task_gradle_home(task_temp).into_os_string(),
    );
}

pub(crate) fn task_gradle_home(task_temp: &Path) -> PathBuf {
    let home = task_temp.join("gradle-home");
    #[cfg(windows)]
    let home = crate::windows_path::normalize_windows_path(&home);
    home
}

#[cfg(all(test, windows))]
#[test]
fn mxc_gradle_home_replaces_case_aliases_and_uses_task_scratch() {
    let temp = tempfile::tempdir().unwrap();
    let scratch = temp.path().canonicalize().unwrap();
    let mut env = ChildEnvironment::from([("gradle_user_home".into(), "operator-gradle".into())]);
    use_task_gradle_home(&mut env, &scratch);
    assert_eq!(
        env,
        ChildEnvironment::from([(
            "GRADLE_USER_HOME".into(),
            crate::windows_path::normalize_windows_path(&scratch.join("gradle-home"))
                .into_os_string(),
        )])
    );
    assert!(!scratch.join("gradle-home").exists());
}

#[cfg(all(test, unix))]
mod tests {
    use crate::config::SandboxMode;
    use crate::sandbox_profile::SandboxProfile;
    use crate::sandbox_spawn::{approved_environment_for_plan, ChildEnvironment, SpawnPlan};
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::path::Path;

    fn launch_environment(mode: SandboxMode, scratch: &Path) -> ChildEnvironment {
        let mut profile = SandboxProfile::build(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            scratch.to_path_buf(),
        )
        .unwrap();
        profile.mode = mode;
        profile.worker_jail = true;
        let plan = SpawnPlan::Launcher {
            profile,
            launcher_path: std::env::current_exe().unwrap(),
            task_launcher: None,
            #[cfg(unix)]
            test_trust_anchor: None,
        };
        let request = HashMap::from([("GRADLE_USER_HOME".into(), "/operator/gradle".into())]);
        approved_environment_for_plan(&plan, &request)
    }

    #[test]
    fn strict_gradle_launch_uses_a_fresh_home_in_task_scratch() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().canonicalize().unwrap();
        let env = launch_environment(SandboxMode::Strict, &scratch);
        let expected = scratch.join("gradle-home");
        assert_eq!(
            env.get(OsStr::new("GRADLE_USER_HOME"))
                .map(|v| v.as_os_str()),
            Some(expected.as_os_str())
        );
        assert!(!expected.exists(), "Gradle starts with an empty home");
    }

    #[test]
    fn non_strict_unix_launch_keeps_the_requested_gradle_home() {
        let temp = tempfile::tempdir().unwrap();
        for mode in [
            SandboxMode::Off,
            SandboxMode::Credentials,
            SandboxMode::Standard,
        ] {
            let env = launch_environment(mode, temp.path());
            assert_eq!(
                env.get(OsStr::new("GRADLE_USER_HOME"))
                    .map(|v| v.as_os_str()),
                Some(OsStr::new("/operator/gradle")),
                "{mode:?}"
            );
        }
    }
}

use super::{SandboxHost, SandboxMode};
use crate::{
    access_policy::AccessPolicy, config::Config, pinned_config::PinnedConfig, protocol::Response,
};
use std::{path::PathBuf, sync::Arc};

/// The paired profiles prepare a worker-jail verification file under HOME.
/// Give each pair a separate process and home so a concurrent test cannot
/// replace that file between the two profile builds.
#[cfg(unix)]
pub(super) fn in_isolated_policy_home(test: &str) -> bool {
    const CHILD: &str = "AFT_TEST_ISOLATED_POLICY_HOME";
    if std::env::var(CHILD).ok().as_deref() == Some(test) {
        return true;
    }
    let home = tempfile::Builder::new()
        .prefix("aft-policy-home-")
        .tempdir_in(
            super::absolute_env_path("HOME").expect("profile tests require an absolute HOME"),
        )
        .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .env("HOME", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("1 passed"),
        "isolated profile test did not run: {stdout}"
    );
    false
}

pub(crate) struct SandboxFixture {
    config: parking_lot::RwLock<Arc<Config>>,
    tasks: crate::bash_background::BgTaskRegistry,
    _temporary_storage: tempfile::TempDir,
    #[cfg(any(unix, windows))]
    grants: Arc<super::EscalationGrantState>,
}

impl SandboxFixture {
    pub(crate) fn new(mut config: Config) -> Self {
        let storage = tempfile::tempdir().unwrap();
        config
            .storage_dir
            .get_or_insert_with(|| storage.path().to_path_buf());
        Self {
            config: parking_lot::RwLock::new(Arc::new(config)),
            tasks: crate::bash_background::BgTaskRegistry::default(),
            _temporary_storage: storage,
            #[cfg(any(unix, windows))]
            grants: Arc::default(),
        }
    }

    pub(super) fn strict(project_root: PathBuf) -> Self {
        Self::new(Config {
            project_root: Some(project_root),
            sandbox: crate::config::SandboxConfig {
                profile: crate::config::SandboxRoles {
                    head: SandboxMode::Strict,
                    worker: SandboxMode::Strict,
                },
                ..Default::default()
            },
            ..Default::default()
        })
    }

    pub(crate) fn update_config(&self, update: impl FnOnce(&mut Config)) {
        update(Arc::make_mut(&mut self.config.write()));
    }
}

impl crate::bash_background::TaskRegistryAccess for SandboxFixture {
    fn bash_background(&self) -> &crate::bash_background::BgTaskRegistry {
        &self.tasks
    }
}

impl crate::bash_background::SpawnHost for SandboxFixture {
    fn is_daemon_mode(&self) -> bool {
        false
    }
    fn reload_released_filter_registry(&self) {}
    fn start_changed_files(
        &self,
        _: &str,
        _: &super::SpawnPlan,
    ) -> Option<Arc<crate::bash_changed_files::Capture>> {
        assert_eq!(
            self.config().bash.changed_files,
            crate::config::BashChangedFiles::Off
        );
        None
    }
    fn check_spawn_folder_revocation(&self, _: &str, _: &str) {}
}

impl PinnedConfig for SandboxFixture {
    fn config(&self) -> Arc<Config> {
        self.config.read().clone()
    }
}

impl SandboxHost for SandboxFixture {
    fn access_policy(&self, _: &str) -> Result<AccessPolicy, Response> {
        let config = self.config();
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        Ok(AccessPolicy::from_config(
            &config,
            &self.storage_dir(),
            config.project_root.iter().cloned().collect(),
            &home,
        ))
    }

    fn storage_dir(&self) -> PathBuf {
        self.config.read().storage_dir.clone().unwrap()
    }

    #[cfg(any(unix, windows))]
    fn escalation_grants(&self) -> &Arc<super::EscalationGrantState> {
        &self.grants
    }

    #[cfg(target_os = "linux")]
    fn pin_config(&self) -> Box<dyn super::ConfigPin + '_> {
        struct FixturePin;
        impl super::ConfigPin for FixturePin {}
        // The fixture only updates its config between profile preparations.
        Box::new(FixturePin)
    }
}

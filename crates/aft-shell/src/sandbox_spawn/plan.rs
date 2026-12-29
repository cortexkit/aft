#[cfg(windows)]
use super::windows_host;
#[cfg(unix)]
use super::PreparedTask;
use super::{ChildEnvironment, PathBuf, SandboxMode, SandboxProfile};

/// Complete process-launch decision consumed by a spawn primitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnPlan {
    Unsandboxed,
    /// Windows Credentials and Standard install no OS policy.
    Unenforced {
        mode: SandboxMode,
        worker_gh_fence: bool,
    },
    Host {
        shell_path: PathBuf,
        environment: ChildEnvironment,
    },
    #[cfg(windows)]
    WindowsHost(windows_host::VerifiedInvocation),
    Launcher {
        profile: SandboxProfile,
        launcher_path: PathBuf,
        task_launcher: Option<PathBuf>,
        #[cfg(windows)]
        project_root: PathBuf,
        #[cfg(all(unix, any(test, feature = "test-support")))]
        test_trust_anchor: Option<aft_net::local_secret::trusted_binary::TestTrustAnchor>,
    },
    #[cfg(unix)]
    Prepared {
        plan: Box<SpawnPlan>,
        task: PreparedTask,
    },
    Refused {
        code: &'static str,
        message: String,
        mismatch_class: Option<&'static str>,
    },
}

#[cfg(unix)]
pub(crate) struct PayloadInvocation {
    pub(crate) wrapper_text: super::OsString,
    pub(crate) command_text: super::OsString,
}

#[cfg(unix)]
impl PreparedTask {
    pub(crate) fn invocation(&self) -> Result<PayloadInvocation, String> {
        let wrapper = std::str::from_utf8(&self.0.wrapper_bytes)
            .map_err(|error| format!("verified wrapper payload is not UTF-8: {error}"))?;
        Ok(PayloadInvocation {
            wrapper_text: super::OsString::from(wrapper),
            command_text: super::OsString::from(self.command_text()?),
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn set_program_floor(
        &mut self,
        floor: Option<crate::bash_background::closed_login::ProgramFloor>,
    ) {
        super::Arc::get_mut(&mut self.0)
            .expect("a newly prepared payload has one owner")
            .program_floor = floor;
    }

    pub(crate) fn program_floor(
        &self,
    ) -> Option<&crate::bash_background::closed_login::ProgramFloor> {
        self.0.program_floor.as_ref()
    }
}

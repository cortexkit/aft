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

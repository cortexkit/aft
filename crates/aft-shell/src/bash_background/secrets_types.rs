use super::*;

pub struct Runtime {
    pub(super) ssh: Option<ssh::Runtime>,
    /// What `ssh` had to say when it was stopped.
    pub(super) ended_ssh_lines: Vec<String>,
    pub(super) approval_waits: Option<aft_net::local_secret::approval_wait::ApprovalWaits>,
    pub(in crate::bash_background) ssh_disconnect:
        std::sync::Arc<super::super::ssh_disconnect::Observation>,
    pub(super) proxy: SecretProxy,
    /// The call's Git is a verified Git for Windows.
    pub(super) schannel_git: bool,
    pub(super) bundle: PathBuf,
    pub(crate) lifetime: crate::secret::SecretScope,
    pub(crate) authorization: crate::secret::SecretScope,
    pub(super) armed: bool,
    pub(super) local: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::bash_background) continuation: super::super::secret_handover::Custody,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) git_policy: Option<super::super::secret_handover::GitPolicy>,
}

use super::*;

pub struct Runtime {
    pub(super) ssh: Option<ssh::Runtime>,
    /// What `ssh` had to say when it was stopped.
    pub(super) ended_ssh_lines: Vec<String>,
    pub(super) approval_waits: Option<aft_net::local_secret::approval_wait::ApprovalWaits>,
    pub(super) proxy: SecretProxy,
    /// The call's Git is a verified Git for Windows.
    pub(super) schannel_git: bool,
    pub(super) bundle: PathBuf,
    pub(crate) lifetime: crate::secret::SecretScope,
    pub(crate) authorization: crate::secret::SecretScope,
    pub(super) armed: bool,
    pub(super) local: bool,
}

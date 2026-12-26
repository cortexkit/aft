//! Shell-owned launch and source handling for local secret delivery.

#[cfg(target_os = "linux")]
mod announced;
pub mod approval;
pub mod eligibility;
pub mod helper;
pub mod known_hosts;
pub mod scrub;
pub mod ssh_agent;
#[cfg(unix)]
pub(crate) mod ssh_host_failure;
#[cfg(unix)]
pub(crate) mod ssh_key_copies;
pub mod ssh_sources;
#[cfg(unix)]
pub mod ssh_starter;
pub mod sudo;
#[cfg(unix)]
pub mod sudo_approval;
pub mod sudo_shape;
pub mod trusted_binary;
#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub use crate::secret_proxy::GitSourcesForTest;
pub use aft_db::local_secret::{cards, rules};
#[cfg(windows)]
pub use aft_net::local_secret::windows_job;
pub use aft_net::local_secret::{
    authorization, caller, card_log, env_names, refusal, sealed_text, setting, statement,
};

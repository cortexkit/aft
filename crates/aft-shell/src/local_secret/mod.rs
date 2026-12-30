//! Shell-owned launch and source handling for local secret delivery.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod ancillary;
#[cfg(target_os = "linux")]
pub(crate) mod announced;
pub mod approval;
pub mod eligibility;
pub mod helper;
pub mod known_hosts;
#[cfg(unix)]
pub mod output_reader;
#[cfg(unix)]
pub mod password_approval;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod program_door;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod program_input;
pub mod program_input_shape;
pub mod scrub;
pub mod ssh_agent;
pub(crate) mod ssh_host_failure;
pub(crate) mod ssh_key_copies;
pub mod ssh_sources;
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

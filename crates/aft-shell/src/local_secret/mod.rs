//! Shell-owned launch and source handling for local secret delivery.

pub mod approval;
pub mod eligibility;
pub mod helper;
pub mod known_hosts;
pub mod scrub;
pub mod ssh_agent;
pub mod ssh_sources;
pub mod sudo;
pub mod sudo_shape;
pub mod trusted_binary;
#[cfg(windows)]
pub use aft_base::local_secret::windows_job;
pub use aft_base::local_secret::{
    authorization, caller, env_names, refusal, sealed_text, setting, statement,
};
pub use aft_db::local_secret::{cards, rules};

//! Daemon-owned consent and approval orchestration for local secret delivery.

pub(crate) mod approval;
#[cfg(all(test, unix))]
mod bash_ssh_tests;
#[cfg(all(test, unix))]
mod git_tests;
#[cfg(test)]
mod ssh_sources_tests;
pub(crate) use aft_base::local_secret::*;
pub(crate) use aft_db::local_secret::{cards, rules};
#[cfg(test)]
pub(crate) use aft_engine::local_secret::{helper, known_hosts, ssh_agent};

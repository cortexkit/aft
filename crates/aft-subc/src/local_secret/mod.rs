//! Daemon-owned consent and approval orchestration for local secret delivery.

pub(crate) mod approval;
#[cfg(all(test, unix))]
pub(crate) mod bash_ssh_tests;
#[cfg(all(test, unix))]
pub(crate) mod finished_result_tests;
#[cfg(all(test, unix))]
mod git_tests;
#[cfg(all(test, unix))]
mod known_servers_tests;
mod open_card;
#[cfg(test)]
mod ssh_sources_tests;
pub(crate) use aft_db::local_secret::{cards, rules};
#[cfg(test)]
pub(crate) use aft_engine::local_secret::known_hosts;
pub(crate) use aft_net::local_secret::*;

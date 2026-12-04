//! Daemon-owned consent and approval orchestration for local secret delivery.

pub(crate) mod approval;
pub(crate) use aft_base::local_secret::*;
pub(crate) use aft_db::local_secret::{cards, rules};

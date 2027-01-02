//! Git state for desktop and paired-device management routes.

mod access;
mod runtime;
mod wire;

pub(super) use runtime::Service;
pub(super) use wire::{operation, CAPABILITY, READ, WATCH};

pub(super) use wire::operator_required;

#[cfg(target_os = "macos")]
pub(super) use access::note_agent_open;

#[cfg(test)]
mod tests;

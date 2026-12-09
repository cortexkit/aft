//! Operator views of AFT's shell registry and the desktop's Stop operation.
mod admission;
mod capture;
mod output;
mod runtime;
mod state;
mod wire;
pub(super) use admission::{federated_operator, is_request, operator_refusal, operator_required};
pub(super) use runtime::Service;
pub(super) use wire::CAPABILITY;

#[cfg(test)]
mod samples;

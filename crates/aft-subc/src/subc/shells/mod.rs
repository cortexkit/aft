//! Read-only operator views of AFT's shell registry.
pub mod admission;
pub mod capture;
pub mod output;
pub mod runtime;
pub mod state;
pub mod wire;
pub(super) use admission::{federated_operator, is_request, operator_refusal, operator_required};
pub(super) use runtime::Service;
pub(super) use wire::CAPABILITY;

//! Operator views of AFT's shell registry and Stop from trusted local Desktop
//! or a Callosum-attested phone or paired Desktop route.
mod admission;
mod capture;
mod output;
mod runtime;
mod state;
mod wire;
pub(super) use admission::{
    admit_read_operator, federated_operator, is_request, operator_refusal, operator_required,
};
pub(super) use runtime::Service;
pub(super) use wire::CAPABILITY;

#[cfg(test)]
mod samples;

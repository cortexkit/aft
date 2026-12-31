//! Internal fixtures and accessors for the aft-subc integration test targets.

pub use crate::subc::testing::*;

pub use crate::service_startup::{
    finish_service_startup, finish_service_startup_with, serve_initial_settings,
    supported_service_ack, ServiceResponder,
};

pub mod git_test_support {
    pub use crate::git_test_support::git_command;
}

/// Route a test's local-secret approvals through the daemon's own approval
/// broker, without a daemon connection.
pub fn install_local_secret_provider() {
    crate::local_secret::approval::install_shell_provider();
}

pub async fn approve_program_input(
    broker: aft_engine::local_secret::approval::Broker,
    request: aft_net::local_secret::statement::Request,
) -> aft_engine::local_secret::approval::ProgramInputApproval {
    crate::local_secret::approval::broker_for(broker)
        .program_input(request)
        .await
}

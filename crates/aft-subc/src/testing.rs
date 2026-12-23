//! Internal fixtures and accessors for the aft-subc integration test targets.

pub use crate::subc::testing::*;

pub mod git_test_support {
    pub use crate::git_test_support::git_command;
}

/// Route a test's local-secret approvals through the daemon's own approval
/// broker, without a daemon connection.
pub fn install_local_secret_provider() {
    crate::local_secret::approval::install_shell_provider();
}

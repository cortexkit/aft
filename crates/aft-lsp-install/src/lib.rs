//! Managed language server installation. The engine owns scheduling and publication.

pub mod cache_paths;
pub mod digest;
mod extract;
pub mod github;
pub mod http;
pub mod lease;
pub mod lock;
pub mod npm_run;
pub mod npm_select;
mod quarantine;
pub mod registry;
pub mod relevance;
pub mod tables;
mod terminate;
pub mod validate;
pub mod version;

/// Permanently close the installer child spawn gate and stop its active trees.
/// Call only when the hosting process is exiting.
pub fn shutdown_processes_at_exit() {
    terminate::shutdown();
}

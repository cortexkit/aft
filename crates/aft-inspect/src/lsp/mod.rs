mod analysis_progress;
mod applicability_cache;
mod applicability_snapshot;
pub use applicability_cache::applicability_owner_memory;
pub use applicability_cache::{
    release_applicability_walks, retained_applicability_bytes, take_applicability_walks,
    track_bound_applicability_route, BoundApplicabilityRoute, ReleasedWalks,
};
#[cfg(any(windows, test))]
mod biome_windows;
pub mod child_registry;
pub mod client;
#[doc(hidden)]
pub mod completed_rust_check;
#[cfg(feature = "test-hooks")]
pub use completed_rust_check::trace::CompletedRustCheckTrace;
#[cfg(feature = "test-hooks")]
pub use completed_rust_check::FingerprintProbe;
mod diagnostic_registration;
pub mod diagnostics;
pub mod document;
mod edit_diagnostics;
pub mod environmental;
pub(crate) mod event_ingress;
pub mod fresh_wait;
mod initialize_cancellation;
pub mod jsonrpc;
pub mod manager;
pub mod pending_changes;
pub mod position;
pub mod pull_params;
pub mod registry;
pub mod roots;
pub mod server_start;
mod sourcekit;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod transport;
pub mod tsconfig_membership;
pub(crate) mod typescript_diagnostics;
#[doc(hidden)]
pub mod typescript_project;
pub(crate) mod typescript_temp;
#[doc(hidden)]
pub use typescript_temp::sweep as sweep_typescript_temps;
mod writer;

/// LSP subsystem error type.
#[derive(Debug)]
pub enum LspError {
    Io(std::io::Error),
    Json(serde_json::Error),
    ServerNotReady(String),
    ServerDisconnected(String),
    TypeScriptSdkUnavailable(String),
    Timeout(String),
    ProxyNotReaped(String),
    ServerError {
        code: i32,
        message: String,
    },
    NotFound(String),
    /// The worker's sandbox could not be set up, so nothing was started.
    SandboxUnavailable(String),
    ProjectClosed,
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
            Self::ServerNotReady(message)
            | Self::ServerDisconnected(message)
            | Self::TypeScriptSdkUnavailable(message) => write!(f, "server not ready: {message}"),
            Self::Timeout(message) => write!(f, "timeout: {message}"),
            Self::ProxyNotReaped(message) | Self::SandboxUnavailable(message) => {
                f.write_str(message)
            }
            Self::ServerError { code, message } => {
                write!(f, "server error {code}: {message}")
            }
            Self::NotFound(message) => write!(f, "not found: {message}"),
            Self::ProjectClosed => write!(f, "project closed; reopen the project and retry"),
        }
    }
}

impl std::error::Error for LspError {}

impl From<std::io::Error> for LspError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for LspError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub(crate) fn merge_json_override(base: &mut serde_json::Value, override_value: serde_json::Value) {
    match (base, override_value) {
        (serde_json::Value::Object(base), serde_json::Value::Object(override_fields)) => {
            for (key, value) in override_fields {
                if let Some(existing) = base.get_mut(&key) {
                    merge_json_override(existing, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, value) => *base = value,
    }
}

fn check_lsp_initialization_options(
    config: &crate::config::Config,
    id: &str,
) -> Result<(), LspError> {
    if config
        .invalid_lsp_initialization_options
        .iter()
        .any(|name| name == id)
    {
        return Err(LspError::ServerNotReady(format!(
            "The startup options for language server {id} are invalid. Ask the person to correct them, then retry."
        )));
    }
    Ok(())
}

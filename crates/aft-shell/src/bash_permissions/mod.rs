//! Bash permission scanner for hoisted bash.
//!
//! Ports OpenCode's tree-sitter-based permission scan that walks the parsed
//! command tree to identify sub-commands that touch external directories or
//! match permission rules.

pub mod arity;
pub mod scan;
#[doc(hidden)]
pub mod synthetic_load;
#[cfg(unix)]
pub(crate) mod writes;

mod executable_case;
mod heredoc;
mod host;
pub use host::PermissionScanHost;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionAsk {
    pub kind: PermissionKind,
    pub patterns: Vec<String>,
    pub always: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Set only on the scanner's fail-closed ask for a command it could not
    /// parse. The ask's single `*` pattern then stands for commands nobody
    /// has read, so a host must not let an allow rule settle it; the OpenCode
    /// 2 plugin uses this to keep asking. Omitted from JSON when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
    /// Actual command targets, before an optional parent-folder scope is
    /// offered. Retry coverage must not depend on whether that probe succeeded.
    #[serde(skip)]
    pub targets: Vec<crate::access_policy::AccessGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionKind {
    #[serde(rename = "external_directory")]
    ExternalDirectory,
    #[serde(rename = "bash")]
    Bash,
}

/// Scan a bash command and return the list of permission asks needed.
pub fn scan(command: &str, ctx: &dyn PermissionScanHost) -> Vec<PermissionAsk> {
    scan::scan(command, ctx)
}

use crate::path_identity::lexical_normalize as normalize_path;
pub(crate) use crate::system_temp::is_system_temp_path;

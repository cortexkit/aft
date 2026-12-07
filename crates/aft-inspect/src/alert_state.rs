//! Accepted language-server diagnostic snapshots.
//!
//! A blocking `aft_inspect` passes these snapshots to the response it builds,
//! which reports inline diagnostics and aggregate error and warning counts.
//! The snapshots stay here so every producer keeps its identity until the
//! response is built; flattening them earlier would erase producer ownership.

use crate::lsp::diagnostics::StoredDiagnostic;
use crate::lsp::roots::ServerKey;

/// One complete diagnostics snapshot that LSP accepted for one producer and
/// one document version. An empty `diagnostics` vector is an accepted clean
/// report, not an omitted or pending report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedDiagnosticSnapshot {
    pub server_key: ServerKey,
    pub document_version: i32,
    pub diagnostics: Vec<StoredDiagnostic>,
    pub(crate) watched_epoch: Option<(crate::lsp::client::ServerInstanceId, u64)>,
}

impl AcceptedDiagnosticSnapshot {
    pub fn new(
        server_key: ServerKey,
        document_version: i32,
        diagnostics: Vec<StoredDiagnostic>,
    ) -> Self {
        Self {
            server_key,
            document_version,
            diagnostics,
            watched_epoch: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }
}

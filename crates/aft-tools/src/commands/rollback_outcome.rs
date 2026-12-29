//! Shared recovery reporting for mutating commands.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub(super) struct RollbackOutcome {
    restored: bool,
    deleted: HashSet<PathBuf>,
    failed_deletions: Vec<PathBuf>,
    errors: Vec<String>,
}

impl RollbackOutcome {
    pub(super) fn from_restore(result: Result<(), String>) -> Self {
        match result {
            Ok(()) => Self {
                restored: true,
                deleted: HashSet::new(),
                failed_deletions: Vec::new(),
                errors: Vec::new(),
            },
            Err(error) => Self {
                restored: false,
                deleted: HashSet::new(),
                failed_deletions: Vec::new(),
                errors: vec![error],
            },
        }
    }

    /// The outcome of a rollback that could not put back the files in `left`.
    pub(super) fn from_left(left: &[(PathBuf, String)]) -> Self {
        Self::from_restore(super::multi_file::describe_left(left).map_or(Ok(()), Err))
    }

    pub(super) fn record_deletion(&mut self, path: &Path, result: std::io::Result<()>) {
        match result {
            Ok(()) => {
                self.deleted.insert(path.to_path_buf());
            }
            Err(error) => {
                self.failed_deletions.push(path.to_path_buf());
                self.errors
                    .push(format!("failed to delete {}: {error}", path.display()));
            }
        }
    }

    /// A created file that stays, because it isn't only AFT's any more. Unlike
    /// after a failed deletion, nobody is told to remove it.
    pub(super) fn record_kept(&mut self, path: &Path, reason: &str) {
        self.errors.push(format!("{}: {reason}", path.display()));
    }

    pub(super) fn restored(&self) -> bool {
        self.restored
    }
    pub(super) fn deleted(&self, path: &Path) -> bool {
        self.deleted.contains(path)
    }
    pub(super) fn complete(&self) -> bool {
        self.restored && self.errors.is_empty()
    }

    pub(super) fn append_to(&self, data: &mut Value, checkpoint: Option<&str>) {
        data["rollback_complete"] = self.complete().into();
        if !self.complete() {
            data["rollback_error"] = self.errors.join("; ").into();
            if let Some(checkpoint) = checkpoint {
                data["recovery_checkpoint"] = checkpoint.into();
            }
            if !self.failed_deletions.is_empty() {
                data["recovery_remove_files"] = self
                    .failed_deletions
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .into();
            }
        }
    }

    pub(super) fn failure_message(&self, message: &str, checkpoint: Option<&str>) -> String {
        if self.complete() {
            return message.to_string();
        }
        let mut message = format!("{message}; rollback incomplete: {}", self.errors.join("; "));
        if let Some(checkpoint) = checkpoint {
            message.push_str(&format!("; recovery checkpoint: {checkpoint}"));
        }
        // Checkpoints restore pre-existing files but cannot remove a newly
        // created destination. Name the cleanup still required beside it.
        if !self.failed_deletions.is_empty() {
            let paths = self
                .failed_deletions
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            message.push_str(&format!("; remove created files: {paths}"));
        }
        message
    }
}

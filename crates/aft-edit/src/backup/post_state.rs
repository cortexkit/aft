use std::collections::HashMap;
use std::path::Path;

use super::{latency, BackupEntry, BackupStore};
use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::error::AftError;

pub(super) const FILE_NAME: &str = "post-state.json";

pub fn external_change_warning(checkpoint: &str) -> String {
    format!(
        "The file had changed outside AFT; its content was saved as checkpoint '{checkpoint}' \
         ({} restore name={checkpoint}) before undoing.",
        aft_base::host_tool_names::reply_tool_name("aft_safety")
    )
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_undo_warning_preserves_the_checkpoint_name() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let safety = if bare { "safety" } else { "aft_safety" };
            assert_eq!(super::external_change_warning("aft_safety"), format!("The file had changed outside AFT; its content was saved as checkpoint 'aft_safety' ({safety} restore name=aft_safety) before undoing."), "{catalog}");
        });
    }
}

#[derive(Clone, Copy)]
pub(super) enum PostStateDurability {
    BestEffort,
    Required,
}

impl BackupStore {
    pub(super) fn post_state_file_is_missing(&self, session: &str, key: &Path) -> bool {
        self.session_dir(session).is_some_and(|dir| {
            let path = dir.join(Self::path_hash(key)).join(FILE_NAME);
            // A present but invalid annotation is not an interrupted write.
            matches!(path.symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
        })
    }

    pub(super) fn persist_stack_post_states(
        &self,
        session: &str,
        key: &Path,
        retained: &[BackupEntry],
        durability: PostStateDurability,
    ) -> Result<(), AftError> {
        // Rewriting from retained entries prunes stale sidecar rows.
        let _post_state = latency::time(latency::Part::PostState);
        if let Err(error) = self.write_post_states(session, key, retained, durability) {
            if matches!(durability, PostStateDurability::Required) {
                return Err(error);
            }
            crate::slog_warn!(
                "backup fingerprints not recorded for {}: {error}",
                key.display()
            );
        }
        Ok(())
    }

    pub(super) fn write_post_states(
        &self,
        session: &str,
        key: &Path,
        stack: &[BackupEntry],
        durability: PostStateDurability,
    ) -> Result<(), AftError> {
        let Some(session_dir) = self.session_dir(session) else {
            return Ok(());
        };
        let path = session_dir.join(Self::path_hash(key)).join(FILE_NAME);
        let states: HashMap<_, _> = stack
            .iter()
            .filter_map(|entry| {
                entry
                    .post_state
                    .as_ref()
                    .map(|state| (entry.backup_id.clone(), state.to_meta_string()))
            })
            .collect();
        let write_error = |error: &dyn std::fmt::Display| AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        };
        let bytes = serde_json::to_vec(&states).map_err(|error| write_error(&error))?;
        // Keep ordinary annotations off the durable metadata path; only a
        // copied stack needs its fingerprint durable before the receipt is done.
        let sync = match durability {
            PostStateDurability::BestEffort => AtomicWriteDurability::None,
            PostStateDurability::Required => AtomicWriteDurability::FileAndDirectory,
        };
        crate::production_storage::refuse_write(&path).map_err(|error| write_error(&error))?;
        atomic_write(&path, &bytes, sync).map_err(|error| write_error(&error))?;
        crate::write_ledger::credit(
            crate::write_ledger::Domain::Backups,
            key.display().to_string(),
            bytes.len() as u64,
            0,
        );
        Ok(())
    }
}

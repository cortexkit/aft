//! Durable undo-stack discovery.
//!
//! A session's tracked files are the union of the stacks this process holds in
//! memory and every loadable, non-empty stack whose `meta.json` sits in the
//! session's backup directory. [`discover_session_stacks`] is the one
//! implementation of that directory pass. Restore points and explicit status
//! run it, and every pass reads each `meta.json` afresh.

use super::{
    check_backup_meta_version, is_loadable_backup_path, meta_entry_count, refuse_live_history_file,
    AftError, BackupIoBudget, BackupStore, DiskMeta,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

/// How far one discovery pass may go before it gives up. A pass that stops
/// early fails instead of returning the stacks it saw so far.
pub(super) struct DiscoveryLimits {
    pub(super) budget: BackupIoBudget,
    pub(super) entry_limit: usize,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) examined: Arc<AtomicU64>,
}

impl BackupStore {
    pub(super) fn eligible_disk_paths(
        &self,
        session: &str,
        generation: super::HistoryGeneration,
    ) -> Result<Vec<PathBuf>, AftError> {
        let Some(dir) = self.session_dir(session) else {
            return Ok(Vec::new());
        };
        let mut paths = Vec::new();
        discover_session_stacks_with(
            &dir,
            &self.discovery_limits(BackupIoBudget::request()),
            |meta, count| {
                if super::stack_has_generation(meta, count, generation) {
                    if let Some(path) = meta.get("path").and_then(serde_json::Value::as_str) {
                        paths.push(PathBuf::from(path));
                    }
                }
            },
        )?;
        Ok(paths)
    }

    /// Discover durable paths without making their stacks resident again.
    pub(super) fn read_session_disk_index(
        &self,
        session: &str,
    ) -> Result<HashMap<PathBuf, DiskMeta>, AftError> {
        self.read_session_disk_index_with_budget(session, BackupIoBudget::request())
    }

    pub(super) fn read_session_disk_index_with_budget(
        &self,
        session: &str,
        budget: BackupIoBudget,
    ) -> Result<HashMap<PathBuf, DiskMeta>, AftError> {
        let Some(session_dir) = self.session_dir(session) else {
            return Ok(HashMap::new());
        };
        discover_session_stacks(&session_dir, &self.discovery_limits(budget))
    }
}

/// Discover every loadable, non-empty stack in `session_dir`. Any entry that
/// cannot be read or understood fails the whole pass: an incomplete scan must
/// never certify that history is absent.
pub(super) fn discover_session_stacks(
    session_dir: &Path,
    limits: &DiscoveryLimits,
) -> Result<HashMap<PathBuf, DiskMeta>, AftError> {
    discover_session_stacks_with(session_dir, limits, |_, _| {})
}

pub(super) fn discover_session_stacks_with(
    session_dir: &Path,
    limits: &DiscoveryLimits,
    mut stack: impl FnMut(&serde_json::Value, usize),
) -> Result<HashMap<PathBuf, DiskMeta>, AftError> {
    if !session_dir.exists() {
        return Ok(HashMap::new());
    }
    let session_error = |message: String| AftError::IoError {
        path: session_dir.display().to_string(),
        message,
    };
    let mut path_dirs =
        std::fs::read_dir(session_dir).map_err(|error| session_error(error.to_string()))?;
    let mut per_session = HashMap::new();
    let mut examined = 0;
    loop {
        // Check before advancing ReadDir, including entries that will be
        // ignored. An incomplete scan must never certify absent history.
        limits.budget.check(session_dir)?;
        if examined >= limits.entry_limit {
            return Err(session_error(format!(
                "backup stack discovery reached its {}-entry limit; use per-file undo or retry",
                limits.entry_limit
            )));
        }
        let Some(path_entry) = path_dirs.next() else {
            break;
        };
        examined += 1;
        #[cfg(any(test, feature = "test-support"))]
        limits.examined.fetch_add(1, Ordering::Relaxed);
        let path_entry = path_entry.map_err(|error| session_error(error.to_string()))?;
        let path_dir = path_entry.path();
        let meta_path = path_dir.join("meta.json");
        // A stack is a directory holding `meta.json`. Any other entry holds no
        // stack: files such as `session.json`, and directories without
        // metadata such as `.locks`.
        if !meta_path.exists() {
            continue;
        }
        let meta_error = |message: String| AftError::IoError {
            path: meta_path.display().to_string(),
            message,
        };
        refuse_live_history_file(&meta_path).map_err(|error| meta_error(error.to_string()))?;
        let content =
            std::fs::read_to_string(&meta_path).map_err(|error| meta_error(error.to_string()))?;
        let meta = serde_json::from_str::<serde_json::Value>(&content)
            .map_err(|error| meta_error(error.to_string()))?;
        let schema_version = meta
            .get("schema_version")
            .and_then(serde_json::Value::as_u64);
        check_backup_meta_version(&meta_path, schema_version)
            .map_err(|refusal| meta_error(refusal.to_string()))?;
        let path = meta
            .get("path")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| meta_error("backup meta missing path".to_string()))?;
        if !is_loadable_backup_path(Path::new(path), &path_dir) {
            continue;
        }
        let count = meta_entry_count(&meta)
            .ok_or_else(|| meta_error("backup meta missing entry count".to_string()))?;
        if count > 0 {
            stack(&meta, count);
            per_session.insert(
                PathBuf::from(path),
                DiskMeta {
                    dir: path_dir,
                    count,
                },
            );
        }
    }
    Ok(per_session)
}

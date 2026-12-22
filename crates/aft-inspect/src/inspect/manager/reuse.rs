use std::path::PathBuf;

mod family;
mod pass;
use std::sync::Arc;

use serde_json::Value;

use super::{
    cached_tier2_aggregate_usable, current_project_files, freshness_record_relative_key,
    load_contribution_freshness, FileContribution, InspectCache, InspectJob, InspectScanSuccess,
    Tier2ReuseOptions,
};

pub(super) struct SharedTier2Success {
    pub(super) scanned_files: Vec<PathBuf>,
    pub(super) contributions: Vec<FileContribution>,
    pub(super) aggregate: Arc<Value>,
}

impl SharedTier2Success {
    pub(super) fn into_owned(self) -> InspectScanSuccess {
        InspectScanSuccess {
            scanned_files: self.scanned_files,
            contributions: self.contributions,
            // Public result callers may modify their response without changing the cache.
            aggregate: Arc::unwrap_or_clone(self.aggregate),
        }
    }
}

pub(super) fn quick_reuse_success(
    job: &InspectJob,
    cache: &InspectCache,
    options: &Tier2ReuseOptions,
) -> Result<Option<SharedTier2Success>, String> {
    let cached_records = load_contribution_freshness(cache, job.category)?;
    let current_by_relative = current_project_files(&job.project_root, &job.scope_files);
    if cached_records.len() != current_by_relative.len() {
        return Ok(None);
    }
    let census = crate::inspect::inventory::current(&job.project_root);
    for record in &cached_records {
        let relative = freshness_record_relative_key(record);
        let Some(current_file) = current_by_relative.get(&relative) else {
            return Ok(None);
        };
        // The census of the request that started this pass already has the
        // file's state; a background pass has no census and reads its own.
        let stamp = census
            .as_ref()
            .and_then(|census| census.stamp(current_file));
        let unchanged = match stamp {
            Some(stamp) => Ok(record.freshness.matches_state(stamp)),
            None => std::fs::metadata(current_file)
                .map(|metadata| record.freshness.matches_metadata(&metadata)),
        };
        match unchanged {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "failed to stat {} for tier2 quick reuse: {error}",
                    current_file.display()
                ));
            }
        }
    }

    let contribution_set_hash = cache
        .contribution_set_hash_for_config(job.category, job.config.as_ref())
        .map_err(|error| error.to_string())?;
    let Some(aggregate) = cache
        .load_aggregate_if_hash_matches(job.category, &contribution_set_hash)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if !cached_tier2_aggregate_usable(job.category, options, &aggregate) {
        return Ok(None);
    }

    cache
        .touch_tier2_last_full_run(job.category)
        .map_err(|error| error.to_string())?;
    Ok(Some(SharedTier2Success {
        scanned_files: Vec::new(),
        contributions: Vec::new(),
        aggregate,
    }))
}

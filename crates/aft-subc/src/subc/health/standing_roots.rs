use super::{resolved_path_drift_refusal, standing_artifact_key_from_record, ProjectRootId};
use crate::config::IndexRootConfig;
use crate::db::TrackedConnection;
use crate::scoped_key::{ResolvedStandingRoot, ScopedKeyError, StandingHealthReader};
use std::{collections::BTreeMap, path::Path, sync::Arc};

#[derive(Clone)]
pub(super) struct StandingHealthEntry {
    pub(super) literal_path: String,
    pub(super) root_id: Option<ProjectRootId>,
    pub(super) artifact_key: Option<String>,
    pub(super) refusal: Option<String>,
}

/// Observe pinned-path refusals without creating or reconciling durable state.
pub(super) fn standing_health_entries(
    actor_entries: &[(ProjectRootId, Arc<crate::context::AppContext>)],
) -> Vec<StandingHealthEntry> {
    let mut snapshots = actor_entries
        .iter()
        .map(|(root_id, ctx)| (root_id.clone(), ctx.config()))
        .collect::<Vec<_>>();
    snapshots.sort_by(|(left, _), (right, _)| left.as_path().cmp(right.as_path()));
    let Some((_, config)) = snapshots
        .iter()
        .find(|(_, config)| config.harness.is_some())
        .or_else(|| snapshots.first())
    else {
        return Vec::new();
    };
    if config.index.roots.is_empty() {
        return Vec::new();
    }

    let storage = crate::storage_path::storage_dir(config.storage_dir.as_deref());
    let database = crate::db::open_readonly(&storage.join("aft.db")).ok();
    let mut reader = StandingHealthReader::default();
    let mut entries = BTreeMap::new();
    for root in &config.index.roots {
        entries.entry(root.path.clone()).or_insert_with(|| {
            standing_health_entry(root, database.as_ref(), || {
                reader.resolve(&root.path, &storage)
            })
        });
    }
    entries.into_values().collect()
}

fn standing_health_entry(
    root: &IndexRootConfig,
    database: Option<&TrackedConnection>,
    resolve: impl FnOnce() -> Result<ResolvedStandingRoot, ScopedKeyError>,
) -> StandingHealthEntry {
    let recorded = database
        .and_then(|database| {
            crate::db::standing_roots::get_standing_root(database, &root.path).ok()
        })
        .flatten();
    match resolve() {
        Ok(resolved) => {
            let refusal = recorded
                .as_ref()
                .and_then(|record| resolved_path_drift_refusal(record, &resolved));
            let use_recorded_identity = refusal.is_some();
            let root_path = if use_recorded_identity {
                recorded
                    .as_ref()
                    .map(|record| record.resolved_target.as_str())
                    .unwrap_or(&resolved.resolved_target)
            } else {
                &resolved.resolved_target
            };
            let artifact_key = if use_recorded_identity {
                recorded
                    .as_ref()
                    .and_then(standing_artifact_key_from_record)
                    .or_else(|| Some(resolved.artifact_key.clone()))
            } else {
                Some(resolved.artifact_key)
            };
            StandingHealthEntry {
                literal_path: root.path.clone(),
                root_id: ProjectRootId::from_path(Path::new(root_path)).ok(),
                artifact_key,
                refusal,
            }
        }
        Err(error) => StandingHealthEntry {
            literal_path: root.path.clone(),
            root_id: recorded.as_ref().and_then(|record| {
                ProjectRootId::from_path(Path::new(&record.resolved_target)).ok()
            }),
            artifact_key: recorded
                .as_ref()
                .and_then(standing_artifact_key_from_record),
            refusal: Some(format!("standing root resolution failed: {error}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::standing_roots::{ensure_standing_root, StandingRootRecord};
    use crate::subc::health::{standing_root_health_value, unhosted_standing_health_snapshot};

    #[test]
    fn health_standing_reader_preserves_bytes_and_observes_new_pins() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(project.path()).unwrap();
        let db_path = storage.path().join("aft.db");
        let mut writer = crate::db::open(&db_path).unwrap();
        let db = crate::db::open_readonly(&db_path).unwrap();
        let mut reader = StandingHealthReader::default();
        let root = IndexRootConfig {
            path: path.to_str().unwrap().to_owned(),
            indexes: vec![],
        };
        let serialized = |entry: StandingHealthEntry| {
            serde_json::to_vec(&serde_json::json!({
                "root": standing_root_health_value(unhosted_standing_health_snapshot(&entry), Some(&entry)),
                "artifact_key": entry.artifact_key,
            }))
            .unwrap()
        };
        let compare = |reader: &mut StandingHealthReader, root: &IndexRootConfig| {
            let old = standing_health_entry(root, Some(&db), || {
                crate::scoped_key::resolve_standing_root_in_storage(
                    &root.path,
                    storage.path(),
                    false,
                )
            });
            let new = standing_health_entry(root, Some(&db), || {
                reader.resolve(&root.path, storage.path())
            });
            let refusal = new.refusal.clone();
            assert_eq!(serialized(new), serialized(old));
            refusal
        };
        assert_eq!(compare(&mut reader, &root), None);

        // A newly written alias supplies an incompatible pin for the same
        // target. The reader must not keep an old SQLite snapshot across roots.
        ensure_standing_root(
            &mut writer,
            &StandingRootRecord {
                literal_path: path.join("alias").to_str().unwrap().to_owned(),
                resolved_target: root.path.clone(),
                resolved_git_toplevel: Some(root.path.clone()),
                scoped_relative_path: Some("not-the-existing-scope".to_owned()),
            },
            &[],
        )
        .unwrap();
        assert!(compare(&mut reader, &root)
            .unwrap()
            .contains("existing standing repository identity cannot be recovered"));
    }
}

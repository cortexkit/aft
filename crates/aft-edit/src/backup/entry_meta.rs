//! Disk and database codecs for backup entry metadata.

use super::*;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BackupEntryDiskMetadata {
    pub(super) history_generation: HistoryGeneration,
    pub(super) mode: Option<u32>,
    pub(super) link_target: Option<PathBuf>,
    pub(super) created_dirs: Vec<PathBuf>,
    pub(super) post_state: Option<PathFingerprint>,
    pub(super) external_change_before: bool,
    pub(super) external_change_checkpoint: Option<String>,
    pub(super) link_to: Option<PathBuf>,
    pub(super) hardlink_detached: bool,
    pub(super) imported_guard: Option<crate::agent_data::ImportedGuard>,
}

fn generation_from_meta(meta: Option<&serde_json::Value>) -> HistoryGeneration {
    match meta.and_then(|meta| meta.get("history_generation")) {
        None => HistoryGeneration::default(),
        Some(value) => HistoryGeneration::deserialize(value).unwrap_or(HistoryGeneration::INVALID),
    }
}

pub(super) fn generation_from_restore_meta(value: Option<&str>) -> HistoryGeneration {
    generation_from_meta(
        value
            .and_then(|value| serde_json::from_str(value).ok())
            .as_ref(),
    )
}

pub(super) fn generation_from_row(row: &BackupRow) -> HistoryGeneration {
    generation_from_restore_meta(row.restore_meta.as_deref())
}

pub(super) fn stack_has_generation(
    meta: &serde_json::Value,
    count: usize,
    generation: HistoryGeneration,
) -> bool {
    let entries = meta.get("entries").and_then(serde_json::Value::as_array);
    // Older layouts can have a count but no per-entry metadata.
    if generation.is_initial() && entries.is_none_or(|entries| entries.len() < count) {
        return true;
    }
    entries.is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| generation_from_meta(Some(entry)) == generation)
    })
}

fn add_generation(meta: &mut serde_json::Value, generation: HistoryGeneration) {
    if !generation.is_initial() {
        meta["history_generation"] = serde_json::json!(generation);
    }
}

/// Refuse, by name, backup metadata (`meta.json` or the session marker) whose
/// `schema_version` is above [`SCHEMA_VERSION`], or any of it while the storage
/// root's reader floor is above this build. Only the version field is looked
/// at, so a newer layout is never misread as an older one. `meta` is the
/// already-parsed document when the caller has it; otherwise the file is read.
pub(super) fn check_backup_meta_format(
    meta_path: &Path,
    meta: Option<&serde_json::Value>,
) -> Result<(), crate::persisted_format::UnsupportedPersistedFormat> {
    let version = match meta {
        Some(meta) => meta.get("schema_version").and_then(|value| value.as_u64()),
        None => read_history_file(meta_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|meta| meta.get("schema_version")?.as_u64()),
    };
    check_backup_meta_version(meta_path, version)
}

pub(super) fn check_backup_meta_version(
    meta_path: &Path,
    version: Option<u64>,
) -> Result<(), crate::persisted_format::UnsupportedPersistedFormat> {
    crate::persisted_format::gate(
        crate::persisted_format::PersistedStore::BackupMeta,
        meta_path,
        meta_path,
        version,
    )
}

pub(super) fn restore_metadata_json(entry: &BackupEntry) -> String {
    let mut value = serde_json::json!({
        "version": if entry.imported_guard.is_some() { DB_RESTORE_META_VERSION } else { ORDINARY_DB_RESTORE_META_VERSION },
        "mode": entry.mode,
        "link_target": entry.link_target.as_ref().map(|target| target.display().to_string()),
        "created_dirs": entry
            .created_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>(),
        "post_state": entry.post_state.as_ref().map(PathFingerprint::to_meta_string),
        "external_change_before": entry.external_change_before,
        "external_change_checkpoint": entry.external_change_checkpoint,
        "link_to": entry.link_to.as_ref().map(|key| key.display().to_string()),
        "hardlink_detached": entry.hardlink_detached,
    });
    if let Some(guard) = &entry.imported_guard {
        value["imported_guard"] = serde_json::json!(guard);
    }
    add_generation(&mut value, entry.history_generation);
    value.to_string()
}

pub(super) fn restore_metadata_from_json(value: &str) -> Option<BackupEntryDiskMetadata> {
    let value: serde_json::Value = serde_json::from_str(value).ok()?;
    let version = value.get("version")?.as_u64()?;
    if !(1..=u64::from(DB_RESTORE_META_VERSION)).contains(&version) {
        return None;
    }

    let mode = value.get("mode")?;
    if !mode.is_null()
        && mode
            .as_u64()
            .and_then(|mode| u32::try_from(mode).ok())
            .is_none()
    {
        return None;
    }
    let link_target = value.get("link_target")?;
    if !link_target.is_null() && !link_target.is_string() {
        return None;
    }
    if !value
        .get("created_dirs")?
        .as_array()?
        .iter()
        .all(serde_json::Value::is_string)
    {
        return None;
    }
    if version >= 2 {
        let link_to = value.get("link_to")?;
        if !link_to.is_null() && !link_to.is_string() {
            return None;
        }
        value.get("hardlink_detached")?.as_bool()?;
    }

    Some(restore_metadata_fields(&value))
}

pub(super) fn restore_metadata_fields(value: &serde_json::Value) -> BackupEntryDiskMetadata {
    BackupEntryDiskMetadata {
        history_generation: generation_from_meta(Some(value)),
        mode: value
            .get("mode")
            .and_then(|value| value.as_u64())
            .and_then(|mode| u32::try_from(mode).ok()),
        link_target: value
            .get("link_target")
            .and_then(|value| value.as_str())
            .map(PathBuf::from),
        created_dirs: value
            .get("created_dirs")
            .and_then(|value| value.as_array())
            .map(|dirs| {
                dirs.iter()
                    .filter_map(|dir| dir.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default(),
        post_state: post_state_from_meta(value),
        external_change_before: meta_flag(value, "external_change_before"),
        external_change_checkpoint: meta_string(value, "external_change_checkpoint"),
        link_to: value
            .get("link_to")
            .and_then(|value| value.as_str())
            .map(PathBuf::from),
        hardlink_detached: value
            .get("hardlink_detached")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        imported_guard: crate::agent_data::ImportedGuard::from_meta(value.get("imported_guard")),
    }
}

pub(super) fn backup_head_from_meta(
    entry_meta: Option<&serde_json::Value>,
    index: usize,
) -> BackupEntryHead {
    let backup_id = entry_backup_id(entry_meta, index);
    let timestamp = entry_meta
        .and_then(|meta| meta.get("timestamp"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let order = entry_meta
        .and_then(|meta| meta.get("order"))
        .and_then(parse_order_value)
        .unwrap_or_else(|| legacy_entry_order(timestamp, &backup_id));
    BackupEntryHead {
        order,
        backup_id,
        history_generation: generation_from_meta(entry_meta),
        op_id: entry_meta
            .and_then(|meta| meta.get("op_id"))
            .and_then(|value| value.as_str())
            .map(str::to_string),
    }
}

pub(super) fn entry_backup_id(entry_meta: Option<&serde_json::Value>, index: usize) -> String {
    entry_meta
        .and_then(|meta| meta.get("backup_id"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("disk-{}", index))
}

pub(super) fn entry_from_meta(
    entry_meta: Option<&serde_json::Value>,
    index: usize,
    kind: BackupEntryKind,
    content: BackupContent,
) -> BackupEntry {
    let backup_id = entry_backup_id(entry_meta, index);
    let timestamp = entry_meta
        .and_then(|meta| meta.get("timestamp"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let order = entry_meta
        .and_then(|meta| meta.get("order"))
        .and_then(parse_order_value)
        .unwrap_or_else(|| legacy_entry_order(timestamp, &backup_id));
    let link_target = if kind == BackupEntryKind::Symlink {
        entry_meta
            .and_then(|meta| meta.get("link_target"))
            .and_then(|value| value.as_str())
            .map(PathBuf::from)
            .or_else(|| {
                let bytes = match &content {
                    BackupContent::Captured(bytes) => Arc::clone(bytes),
                    BackupContent::OnDisk { path, .. } => std::fs::read(path).ok()?.into(),
                };
                Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
            })
    } else {
        None
    };
    BackupEntry {
        backup_id,
        history_generation: generation_from_meta(entry_meta),
        content,
        timestamp,
        order,
        description: entry_meta
            .and_then(|meta| meta.get("description"))
            .and_then(|value| value.as_str())
            .unwrap_or("restored from disk")
            .to_string(),
        op_id: entry_meta
            .and_then(|meta| meta.get("op_id"))
            .and_then(|value| value.as_str())
            .map(str::to_string),
        kind,
        mode: entry_meta
            .and_then(|meta| meta.get("mode"))
            .and_then(|value| value.as_u64())
            .and_then(|mode| u32::try_from(mode).ok()),
        link_target,
        created_dirs: entry_meta
            .and_then(|meta| meta.get("created_dirs"))
            .and_then(|value| value.as_array())
            .map(|dirs| {
                dirs.iter()
                    .filter_map(|dir| dir.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default(),
        post_state: entry_meta.and_then(post_state_from_meta),
        external_change_before: entry_meta
            .is_some_and(|meta| meta_flag(meta, "external_change_before")),
        external_change_checkpoint: entry_meta
            .and_then(|meta| meta_string(meta, "external_change_checkpoint")),
        link_to: entry_meta
            .and_then(|meta| meta.get("link_to"))
            .and_then(|value| value.as_str())
            .map(PathBuf::from),
        renamed_to: entry_meta
            .and_then(|meta| meta_string(meta, "renamed_to"))
            .map(PathBuf::from),
        hardlink_detached: entry_meta
            .and_then(|meta| meta.get("hardlink_detached"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        imported_guard: crate::agent_data::ImportedGuard::from_meta(
            entry_meta.and_then(|meta| meta.get("imported_guard")),
        ),
    }
}

pub(super) fn post_state_from_meta(meta: &serde_json::Value) -> Option<PathFingerprint> {
    meta.get("post_state")
        .and_then(|value| value.as_str())
        .and_then(PathFingerprint::from_meta_string)
}

pub(super) fn meta_flag(meta: &serde_json::Value, name: &str) -> bool {
    meta.get(name)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

pub(super) fn meta_string(meta: &serde_json::Value, name: &str) -> Option<String> {
    meta.get(name)
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

pub(super) fn legacy_entry_from_meta(
    dir: &Path,
    entry_meta: Option<&serde_json::Value>,
    index: usize,
) -> Option<BackupEntry> {
    let kind = entry_kind_from_meta(entry_meta);
    let content = if kind.has_content_file() {
        BackupContent::on_disk(dir.join(format!("{index}.bak"))).ok()?
    } else {
        BackupContent::Captured(Arc::from([]))
    };
    Some(entry_from_meta(entry_meta, index, kind, content))
}

pub(super) fn content_path_from_meta(entry_meta: &serde_json::Value) -> Result<&str, String> {
    let value = entry_meta
        .get("content_path")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "v2 backup entry missing content_path".to_string())?;
    let path = Path::new(value);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(value),
        _ => Err(format!("invalid backup content_path '{value}'")),
    }
}

pub(super) fn sanitize_backup_id(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn content_filename_for_entry(entry: &BackupEntry) -> Option<String> {
    entry.kind.has_content_file().then(|| {
        format!(
            "bak_{}_{}.bak",
            entry.order,
            sanitize_backup_id(&entry.backup_id)
        )
    })
}

pub(super) fn content_bytes_for_disk(entry: &BackupEntry) -> std::io::Result<Arc<[u8]>> {
    Ok(match entry.kind {
        BackupEntryKind::Content => return entry.content_bytes(),
        BackupEntryKind::Symlink => Arc::from(
            entry
                .link_target
                .as_ref()
                .map(|target| target.as_os_str().to_string_lossy().as_bytes().to_vec())
                .unwrap_or_default(),
        ),
        _ => Arc::from([]),
    })
}

pub(super) fn entry_meta_json(entry: &BackupEntry) -> serde_json::Value {
    let mut value = serde_json::json!({
        "backup_id": entry.backup_id,
        "timestamp": entry.timestamp,
        "order": entry.order.to_string(),
        "description": entry.description,
        "op_id": entry.op_id,
        "kind": entry.kind.as_str(),
        "content_path": content_filename_for_entry(entry),
        "mode": entry.mode,
        "link_target": entry.link_target.as_ref().map(|target| target.display().to_string()),
        "created_dirs": entry
            .created_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>(),
        "post_state": entry.post_state.as_ref().map(PathFingerprint::to_meta_string),
        "external_change_before": entry.external_change_before,
        "external_change_checkpoint": entry.external_change_checkpoint,
        "link_to": entry.link_to.as_ref().map(|key| key.display().to_string()),
        "hardlink_detached": entry.hardlink_detached,
    });
    if let Some(renamed) = &entry.renamed_to {
        value["renamed_to"] = serde_json::json!(renamed.display().to_string());
    }
    if let Some(guard) = &entry.imported_guard {
        value["imported_guard"] = serde_json::json!(guard);
    }
    add_generation(&mut value, entry.history_generation);
    value
}

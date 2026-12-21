use super::*;
use crate::backup::namespace::Namespace;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn session_dir(root: &Path, ns: &Namespace) -> PathBuf {
    root.join(&ns.segment)
        .join("checkpoints")
        .join(hash_session(&ns.session))
}

pub(crate) fn locked<T>(
    root: &Path,
    native: &Namespace,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let store = CheckpointStore::for_storage(root.to_owned());
    let _guard = store
        .acquire_mutation_lock()
        .map_err(|error| error.to_string())?;
    let segments = BTreeSet::from([
        native.segment.as_str(),
        crate::backup::namespace::AGENT_SEGMENT,
    ]);
    let mut leases = Vec::new();
    for segment in segments {
        let parent = root.join(segment);
        crate::backup::create_private_durable_dir(&parent).map_err(|error| error.to_string())?;
        let lease = open_checkpoint_namespace_lock(&parent.join("checkpoints"))
            .map_err(|error| error.to_string())?;
        lease.try_lock().map_err(|error| error.to_string())?;
        leases.push(lease);
    }
    run()
}

pub(crate) fn stage(
    root: &Path,
    source: &Namespace,
    target: &Namespace,
    staged: &Path,
) -> Result<BTreeMap<String, String>, String> {
    let source_dir = session_dir(root, source);
    let target_dir = session_dir(root, target);
    let existing = checkpoints(&target_dir, &target.session)?;
    let incoming = checkpoints(&source_dir, &source.session)?;
    let mut renamed = BTreeMap::new();
    if incoming.is_empty() {
        return Ok(renamed);
    }
    let original_names: BTreeSet<_> = incoming.keys().cloned().collect();
    for (name, checkpoint) in &existing {
        stage_checkpoint(&target_dir, staged, name, name, &target.session, checkpoint)?;
    }
    for (old, checkpoint) in &incoming {
        let new = if staged.join(old).exists() {
            if let Some(held) = existing.get(old) {
                if same_copy(
                    &source_dir.join(old),
                    checkpoint,
                    &target_dir.join(old),
                    held,
                )? {
                    continue;
                }
            }
            (2..)
                .map(|n| suffixed(old, n))
                .find(|name| !original_names.contains(name) && !staged.join(name).exists())
                .ok_or("could not find an unused checkpoint name")?
        } else {
            old.clone()
        };
        stage_checkpoint(&source_dir, staged, old, &new, &target.session, checkpoint)?;
        if old != &new {
            renamed.insert(old.clone(), new);
        }
    }
    crate::durability::sync_dir(staged).map_err(|error| error.to_string())?;
    Ok(renamed)
}

fn suffixed(name: &str, number: u64) -> String {
    let suffix = format!("-{number}");
    let end = name.floor_char_boundary(255 - suffix.len());
    format!("{}{suffix}", &name[..end])
}

fn checkpoints(dir: &Path, session: &str) -> Result<BTreeMap<String, DiskCheckpointMeta>, String> {
    let mut checkpoints = BTreeMap::new();
    if !dir.try_exists().map_err(|error| error.to_string())? {
        return Ok(checkpoints);
    }
    if !fs::symlink_metadata(dir)
        .map_err(|error| error.to_string())?
        .is_dir()
    {
        return Err(format!(
            "not a checkpoint session directory: {}",
            dir.display()
        ));
    }
    recover_replaced_checkpoints(dir);
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "invalid checkpoint name")?;
        if !entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
            || validate_checkpoint_name(&name).is_err()
            || !entry.path().join("meta.json").exists()
        {
            continue;
        }
        let raw = fs::read(entry.path().join("meta.json")).map_err(|error| error.to_string())?;
        let meta: DiskCheckpointMeta =
            serde_json::from_slice(&raw).map_err(|error| error.to_string())?;
        if !matches!(
            meta.schema_version,
            CHECKPOINT_SCHEMA_VERSION | IMPORTED_CHECKPOINT_SCHEMA_VERSION
        ) || meta.name != name
            || meta.session_id != session
        {
            return Err(format!(
                "cannot migrate checkpoint metadata at {}",
                entry.path().display()
            ));
        }
        checkpoints.insert(name, meta);
    }
    Ok(checkpoints)
}

fn stage_checkpoint(
    source: &Path,
    staged: &Path,
    old: &str,
    new: &str,
    session: &str,
    meta: &DiskCheckpointMeta,
) -> Result<(), String> {
    let dest = staged.join(new);
    crate::backup::create_private_durable_dir(&dest).map_err(|error| error.to_string())?;
    for file in meta.files.iter().chain(&meta.pending_purge) {
        if !is_safe_blob_name(&file.blob) {
            return Err("invalid checkpoint blob name".into());
        }
        let from = source.join(old).join(&file.blob);
        let to = dest.join(&file.blob);
        if meta
            .pending_purge
            .iter()
            .any(|entry| entry.blob == file.blob)
            && !from.try_exists().map_err(|error| error.to_string())?
        {
            continue;
        }
        copy_blob(&from, &to).map_err(|error| error.to_string())?;
    }
    // Rewrite only the identity; preserve file kinds, purge intent and any
    // import guards even when the checkpoint was saved by another harness.
    let mut meta = serde_json::to_value(meta).map_err(|error| error.to_string())?;
    meta["name"] = new.into();
    meta["session_id"] = session.into();
    let raw = serde_json::to_vec(&meta).map_err(|error| error.to_string())?;
    write_temp_fsync_rename(&dest, "meta.json", &raw).map_err(|error| error.to_string())?;
    crate::durability::sync_dir(&dest).map_err(|error| error.to_string())
}

fn copy_blob(source: &Path, dest: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(io::Error::other("checkpoint blob must be a regular file"));
    }
    // Link immutable blobs on the same filesystem; the prepared directory is
    // published by rename. Keep the legacy name readable until SQLite commits.
    if fs::hard_link(source, dest).is_err() {
        fs::copy(source, dest)?;
        let src = fs::File::open(source)?;
        let dst = fs::File::open(dest)?;
        if blake3::Hasher::new().update_reader(src)?.finalize()
            != blake3::Hasher::new().update_reader(&dst)?.finalize()
        {
            return Err(io::Error::other("checkpoint blob copy did not verify"));
        }
        dst.sync_all()?;
    }
    Ok(())
}

fn same_copy(
    source: &Path,
    incoming: &DiskCheckpointMeta,
    target: &Path,
    existing: &DiskCheckpointMeta,
) -> Result<bool, String> {
    // A copy preserves creation order. Do not fold two independently made
    // checkpoints together just because their bytes happen to match.
    if incoming.created_order != existing.created_order
        || incoming.files.len() != existing.files.len()
        || !incoming.pending_purge.is_empty()
        || !existing.pending_purge.is_empty()
    {
        return Ok(false);
    }
    let by_path: BTreeMap<_, _> = existing
        .files
        .iter()
        .map(|file| (BackupStore::path_key(Path::new(&file.original_path)), file))
        .collect();
    for file in &incoming.files {
        let path = BackupStore::path_key(Path::new(&file.original_path));
        let Some(held) = by_path.get(&path) else {
            return Ok(false);
        };
        if file.kind != held.kind
            || file.mode != held.mode
            || file.target_is_dir != held.target_is_dir
            || blob_hash(source, &file.blob)? != blob_hash(target, &held.blob)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn blob_hash(dir: &Path, blob: &str) -> Result<blake3::Hash, String> {
    if !is_safe_blob_name(blob) {
        return Err("invalid checkpoint blob name".into());
    }
    let path = dir.join(blob);
    if !fs::symlink_metadata(&path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("checkpoint blob must be a regular file".into());
    }
    blake3::Hasher::new()
        .update_reader(fs::File::open(path).map_err(|error| error.to_string())?)
        .map(|hash| hash.finalize())
        .map_err(|error| error.to_string())
}

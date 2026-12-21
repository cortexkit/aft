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
    deadline: Instant,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let mut store = CheckpointStore::for_storage(root.to_owned());
    store.lock_timeout = deadline.saturating_duration_since(Instant::now());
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
    deadline: Instant,
) -> Result<BTreeMap<String, String>, String> {
    let source_dir = session_dir(root, source);
    let target_dir = session_dir(root, target);
    let existing = checkpoints(&target_dir, &target.session, deadline)?;
    let mut incoming = checkpoints(&source_dir, &source.session, deadline)?;
    incoming
        .retain(|_, checkpoint| checkpoint.copied_from_agent.as_deref() != Some(&target.session));
    let mut renamed = BTreeMap::new();
    if incoming.is_empty() {
        return Ok(renamed);
    }
    let original_names: BTreeSet<_> = incoming.keys().cloned().collect();
    for (name, checkpoint) in &existing {
        check_deadline(deadline)?;
        stage_checkpoint(
            &target_dir,
            staged,
            name,
            name,
            &target.session,
            checkpoint,
            deadline,
        )?;
    }
    for (old, checkpoint) in &incoming {
        let new = if staged.join(old).exists() {
            (2..)
                .map(|n| suffixed(old, n))
                .find(|name| !original_names.contains(name) && !staged.join(name).exists())
                .ok_or("could not find an unused checkpoint name")?
        } else {
            old.clone()
        };
        check_deadline(deadline)?;
        stage_checkpoint(
            &source_dir,
            staged,
            old,
            &new,
            &target.session,
            checkpoint,
            deadline,
        )?;
        if old != &new {
            renamed.insert(old.clone(), new);
        }
    }
    crate::durability::sync_dir(staged).map_err(|error| error.to_string())?;
    Ok(renamed)
}

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("checkpoint migration deadline reached".into())
    } else {
        Ok(())
    }
}

fn suffixed(name: &str, number: u64) -> String {
    let suffix = format!("-{number}");
    let end = name.floor_char_boundary(255 - suffix.len());
    format!("{}{suffix}", &name[..end])
}

fn checkpoints(
    dir: &Path,
    session: &str,
    deadline: Instant,
) -> Result<BTreeMap<String, DiskCheckpointMeta>, String> {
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
    recover_replacements(dir, session, deadline)?;
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        check_deadline(deadline)?;
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let path = entry.path();
        if let Some(name) = name.to_str() {
            if let Some(meta) = checkpoint_metadata(&path, name, session)? {
                checkpoints.insert(name.to_owned(), meta);
                continue;
            }
        }
        quarantine(dir, &path)?;
    }
    Ok(checkpoints)
}

fn checkpoint_metadata(
    path: &Path,
    name: &str,
    session: &str,
) -> Result<Option<DiskCheckpointMeta>, String> {
    if validate_checkpoint_name(name).is_err() {
        return Ok(None);
    }
    match fs::symlink_metadata(path) {
        Ok(stat) if !stat.is_dir() => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let raw = match fs::read(path.join("meta.json")) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    if let Some(version) = value.get("schema_version").and_then(|v| v.as_u64()) {
        if version > u64::from(IMPORTED_CHECKPOINT_SCHEMA_VERSION) {
            return Err(format!(
                "unsupported checkpoint schema {version} at {}",
                path.display()
            ));
        }
    }
    let Ok(meta) = serde_json::from_value::<DiskCheckpointMeta>(value) else {
        return Ok(None);
    };
    Ok((matches!(
        meta.schema_version,
        CHECKPOINT_SCHEMA_VERSION | IMPORTED_CHECKPOINT_SCHEMA_VERSION
    ) && meta.name == name
        && meta.session_id == session)
        .then_some(meta))
}

fn recover_replacements(dir: &Path, session: &str, deadline: Instant) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        check_deadline(deadline)?;
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(original) = name
            .to_str()
            .and_then(|n| n.strip_suffix(REPLACED_CHECKPOINT_SUFFIX))
        else {
            continue;
        };
        let aside = entry.path();
        let live = dir.join(original);
        if checkpoint_metadata(&aside, original, session)?.is_none()
            || checkpoint_metadata(&live, original, session)?.is_some()
        {
            quarantine(dir, &aside)?;
            continue;
        }
        match fs::symlink_metadata(&live) {
            Ok(_) => quarantine(dir, &live)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        fs::rename(aside, live).map_err(|error| error.to_string())?;
        crate::durability::sync_dir(dir).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn quarantine(dir: &Path, path: &Path) -> Result<(), String> {
    let depot = dir.with_file_name(".history-quarantine");
    crate::backup::create_private_durable_dir(&depot).map_err(|error| error.to_string())?;
    let key = hash_session(&path.to_string_lossy());
    for index in 0.. {
        let slot = depot.join(format!("{key}-{index}"));
        match fs::create_dir(&slot) {
            Ok(()) => {
                let dest = slot.join(path.file_name().expect("checkpoint entry"));
                fs::rename(path, dest).map_err(|error| error.to_string())?;
                for parent in [&slot, &depot, dir] {
                    crate::durability::sync_dir(parent).map_err(|error| error.to_string())?;
                }
                crate::slog_warn!("quarantined checkpoint data at {}", path.display());
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    unreachable!()
}

fn stage_checkpoint(
    source: &Path,
    staged: &Path,
    old: &str,
    new: &str,
    session: &str,
    meta: &DiskCheckpointMeta,
    deadline: Instant,
) -> Result<(), String> {
    let dest = staged.join(new);
    crate::backup::create_private_durable_dir(&dest).map_err(|error| error.to_string())?;
    let mut copied = BTreeSet::new();
    for (file, pending) in meta
        .files
        .iter()
        .map(|file| (file, false))
        .chain(meta.pending_purge.iter().map(|file| (file, true)))
    {
        check_deadline(deadline)?;
        if !is_safe_blob_name(&file.blob) {
            return Err("invalid checkpoint blob name".into());
        }
        let from = source.join(old).join(&file.blob);
        let to = dest.join(&file.blob);
        if pending && !from.try_exists().map_err(|error| error.to_string())? {
            continue;
        }
        if copied.insert(&file.blob) {
            copy_blob(&from, &to, deadline).map_err(|error| error.to_string())?;
        }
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

fn copy_blob(source: &Path, dest: &Path, deadline: Instant) -> io::Result<()> {
    use std::io::{Read, Seek, Write};
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(io::Error::other("checkpoint blob must be a regular file"));
    }
    // Link immutable blobs on the same filesystem; the prepared directory is
    // published by rename. Keep the legacy name readable until SQLite commits.
    if fs::hard_link(source, dest).is_err() {
        let mut src = fs::File::open(source)?;
        let mut dst = crate::private_storage::options()
            .write(true)
            .read(true)
            .create_new(true)
            .open(dest)?;
        let mut bytes = [0; 64 * 1024];
        let mut expected = blake3::Hasher::new();
        loop {
            check_deadline(deadline).map_err(io::Error::other)?;
            let n = src.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            expected.update(&bytes[..n]);
            dst.write_all(&bytes[..n])?;
        }
        let mut verified = blake3::Hasher::new();
        dst.rewind()?;
        loop {
            check_deadline(deadline).map_err(io::Error::other)?;
            let n = dst.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            verified.update(&bytes[..n]);
        }
        if expected.finalize() != verified.finalize() {
            return Err(io::Error::other("checkpoint blob copy did not verify"));
        }
        dst.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn agent_history_checkpoint_copy_never_overwrites_a_hardlink() {
    let temp = tempfile::tempdir().unwrap();
    let from = temp.path().join("original");
    let to = temp.path().join("staged");
    fs::write(&from, b"checkpoint bytes").unwrap();
    fs::hard_link(&from, &to).unwrap();
    let error = copy_blob(&from, &to, Instant::now() + Duration::from_secs(5)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(from).unwrap(), b"checkpoint bytes");
}

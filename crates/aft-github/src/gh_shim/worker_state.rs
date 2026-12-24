//! What a worker's shell and its reads take from the daemon's own shim state.

use super::*;

pub(crate) fn verified_worker_read_repository(
    repository_at_mint: Option<&str>,
) -> Result<String, String> {
    let paths = StatePaths::from_process().for_daemon();
    let ManifestResolution::Active(manifest) = resolve_manifest(&paths, unix_seconds()) else {
        return Err("worker read relay requires a verified active manifest".into());
    };
    if manifest.manifest_version < 20 {
        return Err("worker read relay requires manifest v20".into());
    }
    let repository =
        repository_at_mint.ok_or("the ticket has no repository snapshot; restart the command")?;
    if !manifest.bindings.contains_key(repository) {
        return Err(live_owners::no_bot_for_ticket(
            &manifest,
            "the ticket's repository snapshot has no signed bot binding",
        )
        .into());
    }
    Ok(repository.to_string())
}

/// Copy the routing data into command-local, non-authoritative state: the owners
/// from Service Connections, or the signed list while it decides.
/// The child still verifies signatures, and the daemon independently checks
/// its own current manifest before serving reads. No cache or audit is shared.
#[cfg(unix)]
#[doc(hidden)]
pub fn seed_worker_state(root: &Path) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        let paths = StatePaths::from_process();
        if live_owners::for_root(&paths.root).view().is_live() {
            // The child has the built-in list and needs only the owners.
            return live_owners::seed_worker(&paths.root, root).map_err(|error| error.to_string());
        }
        if !paths.root.exists() {
            return Ok(());
        }
        let _lock = manifest_acceptance_lock(&paths).map_err(|error| error.to_string())?;
        trust_root::seed_worker(&paths, root).map_err(|error| error.to_string())?;
        let source = match std::fs::File::open(&paths.manifest) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        let mut bytes = Vec::new();
        source
            .take(1_048_577)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 1_048_576 {
            return Err("signed routing manifest exceeds snapshot limit".into());
        }
        let mut destination = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root.join("gh-routing-manifest.json"))
            .map_err(|e| e.to_string())?;
        destination.write_all(&bytes).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(root);
    }
    result
}

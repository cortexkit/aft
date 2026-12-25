//! What a worker's shell and its reads take from the daemon's own shim state.

use super::*;

pub(crate) fn verified_worker_read_repository(
    repository_at_mint: Option<&str>,
) -> Result<String, String> {
    let paths = StatePaths::from_process().for_daemon();
    let manifest = list_in_force(&paths).ok_or(
        "AFT can't tell which repositories have a bot, so it can't read as one; Service Connections doesn't say",
    )?;
    let repository =
        repository_at_mint.ok_or("the ticket has no repository snapshot; restart the command")?;
    if !manifest.bindings.contains_key(repository) {
        return Err(live_owners::no_bot_for_ticket(&manifest).into());
    }
    Ok(repository.to_string())
}

/// Give a worker's shell the owners from Service Connections in a folder of its
/// own. The shell can change that copy, so the daemon checks its own owners
/// before it serves a read. No cache or audit is shared.
#[cfg(unix)]
#[doc(hidden)]
pub fn seed_worker_state(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root)
        .map_err(|e| e.to_string())?;
    let result = live_owners::seed_worker(&StatePaths::process_root(), root);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(root);
    }
    result.map_err(|error| error.to_string())
}

use super::{manifest_guard::manifest_state_was_provisioned, state_paths, StatePaths};
use serde_json::Value;
use std::{fs, io, path::Path};

const MARKER: &str = "ever-governed";

pub(super) fn is_set(root: &Path) -> bool {
    match fs::symlink_metadata(root.join(MARKER)) {
        Ok(_) => true,
        // Only a missing marker establishes that this root has never seen a bot.
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

pub(super) fn governed(root: &Path) -> bool {
    let evidence = |root| is_set(root) || manifest_state_was_provisioned(root);
    evidence(root) || evidence(&state_paths::default_root())
}

pub(super) fn record(root: &Path) -> io::Result<()> {
    let marker = root.join(MARKER);
    if fs::symlink_metadata(&marker).is_ok() {
        return Ok(());
    }
    crate::private_storage::open_root(root)?;
    match crate::private_storage::options()
        .write(true)
        .create_new(true)
        .open(marker)
    {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn process_root() -> std::path::PathBuf {
    StatePaths::process_root()
}

pub(crate) fn observe_binding_reply(root: &Path, agent: &str, reply: &Value) -> io::Result<()> {
    let reply = crate::gh_shim_relay::facade_reply(reply);
    if reply.get("error").is_some() || reply["isError"] == true {
        return Ok(());
    }
    let result = reply.get("result").unwrap_or(&reply);
    let bound = result["repo_binding_generation"].is_u64()
        && result["bindings"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["agent_id"] == agent
                    && row["app_handle_id"]
                        .as_str()
                        .is_some_and(|handle| !handle.is_empty())
                    && row["repository"]
                        .as_str()
                        .and_then(super::canonical_repository_key)
                        .is_some()
            })
        });
    if bound {
        record(root)?;
    }
    Ok(())
}

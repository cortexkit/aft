use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::registry::{ServerDef, ServerKind};
use crate::config::Config;
use crate::lsp::LspError;

const SCRATCH_DIR: &str = "sourcekit-lsp";

/// An AFT-owned path and the scope key computed while its workspace existed.
/// Retaining the key avoids deriving a different Windows path identity after
/// the checkout has been deleted and canonicalization falls back to its input.
#[derive(Clone)]
pub(super) struct ScratchPath {
    scope_key: String,
    path: PathBuf,
}

pub(super) fn for_spawn(
    def: &ServerDef,
    workspace_root: &Path,
    config: &Config,
) -> Result<Option<serde_json::Value>, LspError> {
    if def.kind != ServerKind::SourceKit {
        return Ok(def.initialization_options.clone());
    }
    if has_configured_scratch(def) {
        return Ok(def.initialization_options.clone());
    }
    // Keep the background index with AFT's other rebuildable per-checkout
    // artifacts. The scope key uses the canonical workspace path, so separate
    // checkouts never share a SwiftPM build directory.
    let scratch = scratch_path(&crate::root_cache::cache_root(config), workspace_root);
    // SourceKit creates missing scratch folders recursively. Revalidate the
    // configured cache root immediately before handing SourceKit this pathname.
    crate::root_cache::prepare_third_party_cache_dir(&scratch.path)
        .map_err(LspError::ServerNotReady)?;
    let mut options = serde_json::json!({
        "swiftPM": { "scratchPath": scratch.path.to_string_lossy() }
    });
    if let Some(configured) = def.initialization_options.clone() {
        super::manager::merge_json_override(&mut options, configured);
    }
    Ok(Some(options))
}

/// Return the scratch path only when the manager computed it for this spawn.
/// A user override names storage that AFT must never reclaim.
pub(super) fn computed_scratch_for_spawn(
    def: &ServerDef,
    workspace_root: &Path,
    config: &Config,
    options: Option<&serde_json::Value>,
) -> Option<ScratchPath> {
    if def.kind != ServerKind::SourceKit || has_configured_scratch(def) {
        return None;
    }
    let scratch = scratch_path(&crate::root_cache::cache_root(config), workspace_root);
    let configured = options?
        .pointer("/swiftPM/scratchPath")
        .and_then(serde_json::Value::as_str)?;
    (configured == scratch.path.to_string_lossy().as_ref()).then_some(scratch)
}

fn has_configured_scratch(def: &ServerDef) -> bool {
    def.initialization_options
        .as_ref()
        .and_then(|options| options.pointer("/swiftPM/scratchPath"))
        .is_some()
}

fn scratch_path(cache_root: &Path, workspace_root: &Path) -> ScratchPath {
    let workspace_root = crate::path_identity::canonicalize_normalized(workspace_root);
    let scope_key = crate::path_identity::project_scope_key(&workspace_root);
    let path = cache_root
        .join("inspect")
        .join(&scope_key)
        .join(SCRATCH_DIR);
    ScratchPath { scope_key, path }
}

/// Remove AFT-computed scratch paths after a deleted checkout is shut down.
/// Each path must still match the inspect cache location derived from its
/// workspace root; a tracked value alone is not authority to delete storage.
pub(super) fn remove_sourcekit_scratch_for_deleted_root(
    cache_root: &Path,
    deleted_root: &Path,
    tracked: &[(PathBuf, ScratchPath)],
) -> io::Result<()> {
    let deleted_root = crate::path_identity::canonicalize_normalized(deleted_root);
    match fs::symlink_metadata(&deleted_root) {
        Ok(_) => return Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => return Err(error),
    }
    let inspect = cache_root.join("inspect");
    for (workspace_root, tracked_scratch) in tracked {
        if !workspace_root.starts_with(&deleted_root) {
            continue;
        }
        let scope = inspect.join(&tracked_scratch.scope_key);
        let scratch = scope.join(SCRATCH_DIR);
        if tracked_scratch.path != scratch || !scratch.starts_with(&inspect) {
            continue;
        }
        // Do not remove a symlinked path here: it may lead outside the inspect cache.
        let mut skip = false;
        for directory in [&inspect, &scope, &scratch] {
            match fs::symlink_metadata(directory) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    skip = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    skip = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if !skip {
            fs::remove_dir_all(scratch)?;
        }
    }
    Ok(())
}

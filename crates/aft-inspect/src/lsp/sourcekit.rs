use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::cache_location::pin_cache_child_directory;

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
        // Keep the scope pinned through deletion so a replacement ancestor
        // cannot redirect the cleanup.
        let mut warnings = Vec::new();
        let mut removed = 0;
        let result = (|| {
            let parent = pin_cache_child_directory(&scope)?;
            let name = OsStr::new(SCRATCH_DIR);
            let expected = parent.repair_child(name)?.directory_identity()?;
            parent.repair_remove_child_with_warnings(
                name,
                expected,
                &[],
                &mut removed,
                &mut warnings,
            )
        })();
        for warning in warnings {
            log::warn!("SourceKit scratch cleanup: {warning}");
        }
        if let Err(error) = result {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!(
                    "SourceKit scratch cleanup for {}: {error}",
                    scratch.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct ScratchFixture {
        temp: tempfile::TempDir,
        cache_root: PathBuf,
        tracked: [(PathBuf, ScratchPath); 1],
    }

    impl ScratchFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let cache_parent = root.join("cache-volume");
            fs::create_dir(&cache_parent).unwrap();
            let mut config = Config {
                storage_dir: Some(root.join("storage")),
                cache_dir: Some(cache_parent),
                ..Config::default()
            };
            let warning = crate::root_cache::prepare_cache_root_for_test(&mut config);
            assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
            let cache_root = crate::root_cache::cache_root(&config);
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let scratch = scratch_path(&cache_root, &workspace);
            fs::remove_dir(&workspace).unwrap();
            Self {
                temp,
                cache_root,
                tracked: [(workspace, scratch)],
            }
        }

        fn scratch(&self) -> &Path {
            &self.tracked[0].1.path
        }

        fn clean(&self) {
            remove_sourcekit_scratch_for_deleted_root(
                &self.cache_root,
                &self.tracked[0].0,
                &self.tracked,
            )
            .unwrap();
        }
    }

    #[test]
    fn sourcekit_cleanup_leaves_symlinked_index_alone() {
        let fixture = ScratchFixture::new();
        let target = fixture.temp.path().join("external-index");
        fs::create_dir(&target).unwrap();
        let marker = target.join("index.mdb");
        fs::write(&marker, "keep").unwrap();
        fs::create_dir_all(fixture.scratch().parent().unwrap()).unwrap();
        symlink(&target, fixture.scratch()).unwrap();

        fixture.clean();

        assert_eq!(fs::read_link(fixture.scratch()).unwrap(), target);
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep");
    }

    #[test]
    fn sourcekit_cleanup_leaves_symlinked_cache_root_alone() {
        let fixture = ScratchFixture::new();
        let target = fixture.temp.path().join("external-cache");
        let scratch_relative = fixture.scratch().strip_prefix(&fixture.cache_root).unwrap();
        let external_index = target.join(scratch_relative);
        fs::create_dir_all(&external_index).unwrap();
        let marker = external_index.join("index.mdb");
        fs::write(&marker, "keep").unwrap();
        fs::rename(&fixture.cache_root, fixture.temp.path().join("old-cache")).unwrap();
        symlink(&target, &fixture.cache_root).unwrap();

        fixture.clean();

        assert_eq!(fs::read_link(&fixture.cache_root).unwrap(), target);
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep");
    }

    #[test]
    fn sourcekit_cleanup_removes_regular_index() {
        let fixture = ScratchFixture::new();
        let build = fixture.scratch().join("build");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("index.mdb"), "discard").unwrap();

        fixture.clean();

        assert!(!fixture.scratch().exists());
        assert!(fixture.scratch().parent().unwrap().is_dir());
    }
}

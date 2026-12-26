use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use aft_base::cache_location::pin_cache_child_directory;

use super::registry::{ServerDef, ServerKind};

mod index_progress;
use crate::config::Config;
use crate::lsp::LspError;
pub(super) use index_progress::{
    contains_swift_input, watched_swift_input, IndexProgress, LegacyWait,
};

const SCRATCH_DIR: &str = "sourcekit-lsp";
const APPLE_LAUNCHER: &str = "/usr/bin/sourcekit-lsp";
const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";
const XCODE_DEVELOPER_DIR: &str = "/Applications/Xcode.app/Contents/Developer";

pub(super) fn uses_apple_launcher(def: &ServerDef, config: &Config, binary: &Path) -> bool {
    def.kind == ServerKind::SourceKit
        && !config
            .lsp_servers
            .iter()
            .any(|server| server.id == def.kind.id_str() && !server.binary.is_empty())
        && is_apple_launcher(binary)
}

fn is_apple_launcher(binary: &Path) -> bool {
    cfg!(target_os = "macos")
        && (binary == Path::new(APPLE_LAUNCHER)
            || fs::canonicalize(binary).is_ok_and(|path| path == Path::new(APPLE_LAUNCHER)))
}

pub(super) fn prepare_toolchain_for_spawn(
    root: &Path,
    binary: &mut PathBuf,
    env: &mut HashMap<String, String>,
    select_toolchain: bool,
    scratch: Option<&ScratchPath>,
    options: &mut Option<serde_json::Value>,
) -> Result<(), LspError> {
    let mut scratch_binary = None;
    if select_toolchain {
        if let Some(choice) = probe_apple_toolchain(root, env, true) {
            if let Some(dir) = choice.developer_dir {
                // Keep SwiftPM's subprocesses on the same developer directory as the
                // language server, without changing the environment of other servers.
                env.insert("DEVELOPER_DIR".into(), dir.into());
            }
            crate::slog_info!(
                "SourceKit-LSP in {} selected {} ({})",
                root.display(),
                choice.binary.display(),
                choice.reason
            );
            *binary = choice.binary;
        }
    } else if scratch.is_some() && is_apple_launcher(binary) {
        // A configured Apple launcher still selects a toolchain at runtime.
        // Identify it without changing what the configured binary launches.
        scratch_binary = probe_apple_toolchain(root, env, false).map(|choice| choice.binary);
    }
    if let Some(scratch) = scratch {
        let path = scratch.for_toolchain(scratch_binary.as_deref().unwrap_or(binary));
        crate::root_cache::prepare_third_party_cache_dir(&path)
            .map_err(LspError::ServerNotReady)?;
        if let Some(value) = options
            .as_mut()
            .and_then(|options| options.pointer_mut("/swiftPM/scratchPath"))
        {
            *value = serde_json::json!(path.to_string_lossy());
        }
    }
    Ok(())
}

fn probe_apple_toolchain(
    root: &Path,
    env: &HashMap<String, String>,
    prefer_xcode: bool,
) -> Option<AppleToolchain> {
    if !root.join("Package.swift").is_file() {
        return None;
    }
    let command = |program| {
        let mut command = Command::new(program);
        command
            .envs(env)
            .current_dir(root)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    // Unlike xcrun, xcode-select -p cannot open the install dialog when the
    // developer tools are missing. Don't probe xcrun without a developer directory.
    let selected = probe_path(command("/usr/bin/xcode-select").arg("-p"))
        .filter(|path| path.join("usr/bin").is_dir())?;
    let effective_env = |key| {
        env.get(key)
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os(key))
    };
    resolve_apple_toolchain(
        &selected,
        effective_env("DEVELOPER_DIR").as_deref(),
        effective_env("TOOLCHAINS").as_deref(),
        || prefer_xcode && Path::new(XCODE_DEVELOPER_DIR).join("usr/bin").is_dir(),
        |developer_dir| {
            let mut probe = command("/usr/bin/xcrun");
            if let Some(dir) = developer_dir {
                probe.env("DEVELOPER_DIR", dir);
            }
            probe_path(probe.args(["--find", "sourcekit-lsp"])).filter(|path| path.is_file())
        },
    )
}

fn probe_path(command: &mut Command) -> Option<PathBuf> {
    use crate::process_spawn::CommandExt as _;
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_locked()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = PathBuf::from(
        std::str::from_utf8(&output.stdout)
            .ok()?
            .trim_end_matches(['\r', '\n']),
    );
    path.is_absolute().then_some(path)
}

struct AppleToolchain {
    binary: PathBuf,
    developer_dir: Option<&'static str>,
    reason: &'static str,
}

fn resolve_apple_toolchain(
    selected: &Path,
    developer_dir: Option<&OsStr>,
    toolchains: Option<&OsStr>,
    xcode_installed: impl FnOnce() -> bool,
    mut find: impl FnMut(Option<&'static str>) -> Option<PathBuf>,
) -> Option<AppleToolchain> {
    let explicit = developer_dir.is_some() || toolchains.is_some();
    // Standalone Command Line Tools may lack the Testing module used by
    // SwiftPM tests even when the full Xcode installation can build them.
    if !explicit && selected == Path::new(COMMAND_LINE_TOOLS) && xcode_installed() {
        if let Some(binary) = find(Some(XCODE_DEVELOPER_DIR)) {
            return Some(AppleToolchain {
                binary,
                developer_dir: Some(XCODE_DEVELOPER_DIR),
                reason: "full Xcode preferred to selected Command Line Tools for SwiftPM",
            });
        }
    }
    find(None).map(|binary| AppleToolchain {
        binary,
        developer_dir: None,
        reason: if explicit {
            "DEVELOPER_DIR or TOOLCHAINS override"
        } else {
            "xcode-select developer directory"
        },
    })
}

/// An AFT-owned scratch parent and the scope key computed while its workspace existed.
/// Retaining the key avoids deriving a different Windows path identity after
/// the checkout has been deleted and canonicalization falls back to its input.
#[derive(Clone)]
pub(super) struct ScratchPath {
    scope_key: String,
    path: PathBuf,
}

impl ScratchPath {
    fn for_toolchain(&self, binary: &Path) -> PathBuf {
        // SwiftPM's index build contains compiler-specific modules. Use the
        // resolved executable, not the shared Apple launcher, as its identity.
        let key = crate::path_identity::project_scope_key(binary);
        self.path.join(format!("toolchain-{key}"))
    }
}

pub(super) fn for_spawn(
    def: &ServerDef,
    workspace_root: &Path,
    config: &Config,
) -> Result<Option<serde_json::Value>, LspError> {
    if def.kind != ServerKind::SourceKit {
        return Ok(def.initialization_options.clone());
    }
    // SourceKit normally hides short indexing runs. Inspect needs their
    // completion notifications too, even when there is no UI to update.
    let mut options = serde_json::json!({
        "workDoneProgressDebounceDuration": 0
    });
    if !has_configured_scratch(def) {
        // Keep the background index with AFT's other rebuildable per-checkout
        // artifacts. The scope key uses the canonical workspace path, so separate
        // checkouts never share a SwiftPM build directory.
        let scratch = scratch_path(&crate::root_cache::cache_root(config), workspace_root);
        // SourceKit creates missing scratch folders recursively. Revalidate the
        // configured cache root immediately before handing SourceKit this pathname.
        crate::root_cache::prepare_third_party_cache_dir(&scratch.path)
            .map_err(LspError::ServerNotReady)?;
        options["swiftPM"] = serde_json::json!({ "scratchPath": scratch.path.to_string_lossy() });
    }
    if let Some(configured) = def.initialization_options.clone() {
        super::manager::merge_json_override(&mut options, configured);
    }
    Ok(Some(options))
}

/// Leave the index in the package's own `.build` folder.
pub(super) fn use_package_scratch(def: &ServerDef, options: Option<&mut serde_json::Value>) {
    if has_configured_scratch(def) {
        return;
    }
    if let Some(swift) = options
        .and_then(|options| options.get_mut("swiftPM"))
        .and_then(serde_json::Value::as_object_mut)
    {
        swift.remove("scratchPath");
    }
}

/// Track and return the scratch parent only when AFT computed it for this spawn.
/// A user override names storage that AFT must never reclaim.
pub(super) fn track_computed_scratch(
    def: &ServerDef,
    workspace_root: &Path,
    config: &Config,
    options: Option<&serde_json::Value>,
    tracked: &mut HashMap<PathBuf, ScratchPath>,
) -> Option<ScratchPath> {
    if def.kind != ServerKind::SourceKit || has_configured_scratch(def) {
        return None;
    }
    let scratch = scratch_path(&crate::root_cache::cache_root(config), workspace_root);
    let configured = options
        .and_then(|options| options.pointer("/swiftPM/scratchPath"))
        .and_then(serde_json::Value::as_str);
    if configured == Some(scratch.path.to_string_lossy().as_ref()) {
        tracked.insert(
            crate::path_identity::canonicalize_normalized(workspace_root),
            scratch.clone(),
        );
        return Some(scratch);
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_scratch_is_stable_per_resolved_toolchain_and_distinct_across_toolchains() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        let scratch = scratch_path(&temp.path().join("cache"), &root);
        let scratch_for = |toolchain: &str| {
            let mut binary = temp.path().join(toolchain).join("usr/bin/sourcekit-lsp");
            let mut options = Some(serde_json::json!({"swiftPM": {
                "scratchPath": scratch.path.to_string_lossy(),
                "keepSetting": true,
            }}));
            prepare_toolchain_for_spawn(
                &root,
                &mut binary,
                &mut HashMap::new(),
                false,
                Some(&scratch),
                &mut options,
            )
            .unwrap();
            let options = options.unwrap();
            assert_eq!(options["swiftPM"]["keepSetting"], true);
            PathBuf::from(options["swiftPM"]["scratchPath"].as_str().unwrap())
        };

        let clt = scratch_for("CommandLineTools");
        let xcode = scratch_for("XcodeDefault.xctoolchain");
        assert_eq!(clt.parent(), Some(scratch.path.as_path()));
        assert_eq!(xcode.parent(), Some(scratch.path.as_path()));
        assert_eq!(scratch_for("CommandLineTools"), clt);
        assert_ne!(clt, xcode);
    }

    #[test]
    fn selects_xcode_when_standalone_clt_is_selected() {
        let xcode_binary = PathBuf::from(
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/sourcekit-lsp",
        );
        let choice = resolve_apple_toolchain(
            Path::new(COMMAND_LINE_TOOLS),
            None,
            None,
            || true,
            |dir| {
                assert_eq!(dir, Some("/Applications/Xcode.app/Contents/Developer"));
                Some(xcode_binary.clone())
            },
        )
        .unwrap();
        assert_eq!(choice.binary, xcode_binary);
        assert_eq!(choice.developer_dir, Some(XCODE_DEVELOPER_DIR));
    }

    #[test]
    fn does_not_override_explicit_developer_dir_or_toolchains() {
        for (developer_dir, toolchains) in [
            (Some(OsStr::new(COMMAND_LINE_TOOLS)), None),
            (None, Some(OsStr::new("org.swift.toolchain"))),
        ] {
            let explicit_binary = PathBuf::from("explicit/usr/bin/sourcekit-lsp");
            let choice = resolve_apple_toolchain(
                Path::new(COMMAND_LINE_TOOLS),
                developer_dir,
                toolchains,
                || panic!("explicit toolchain selection must not probe Xcode"),
                |dir| {
                    assert_eq!(dir, None);
                    Some(explicit_binary.clone())
                },
            )
            .unwrap();
            assert_eq!(choice.binary, explicit_binary);
            assert_eq!(choice.developer_dir, None);
        }
    }

    #[test]
    fn keeps_another_selected_xcode_or_clt_without_xcode() {
        for (selected, xcode_installed) in [
            ("/Applications/Xcode-beta.app/Contents/Developer", true),
            (COMMAND_LINE_TOOLS, false),
        ] {
            let selected_binary = Path::new(selected).join("usr/bin/sourcekit-lsp");
            let choice = resolve_apple_toolchain(
                Path::new(selected),
                None,
                None,
                || xcode_installed,
                |dir| {
                    assert_eq!(dir, None);
                    Some(selected_binary.clone())
                },
            )
            .unwrap();
            assert_eq!(choice.binary, selected_binary);
            assert_eq!(choice.developer_dir, None);
        }
    }

    #[test]
    fn retries_clt_when_xcode_has_no_sourcekit() {
        let clt_binary = Path::new(COMMAND_LINE_TOOLS).join("usr/bin/sourcekit-lsp");
        let mut probes = Vec::new();
        let choice = resolve_apple_toolchain(
            Path::new(COMMAND_LINE_TOOLS),
            None,
            None,
            || true,
            |dir| {
                probes.push(dir);
                dir.is_none().then(|| clt_binary.clone())
            },
        )
        .unwrap();
        assert_eq!(probes, [Some(XCODE_DEVELOPER_DIR), None]);
        assert_eq!(choice.binary, clt_binary);
        assert_eq!(choice.developer_dir, None);
    }
}

#[cfg(all(test, unix))]
mod cleanup_tests {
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

    #[test]
    fn sourcekit_cleanup_removes_clt_and_xcode_scratch() {
        let fixture = ScratchFixture::new();
        let scratch = &fixture.tracked[0].1;
        fs::create_dir_all(&scratch.path).unwrap();
        for toolchain in ["CommandLineTools", "XcodeDefault.xctoolchain"] {
            let binary = fixture
                .temp
                .path()
                .join(toolchain)
                .join("usr/bin/sourcekit-lsp");
            let child = scratch.for_toolchain(&binary);
            fs::create_dir(&child).unwrap();
            fs::write(child.join("index.mdb"), "discard").unwrap();
        }

        fixture.clean();

        assert_eq!(
            fs::symlink_metadata(&scratch.path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(scratch.path.parent().unwrap().is_dir());
    }
}

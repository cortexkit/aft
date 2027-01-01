//! Discovery and late adoption of the native runtime in the shared cache.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use crate::{fs_lock, ort_pin, slog_info};

use super::RuntimeStorage;

/// Test-only probe counter for the managed-ONNX resolver (see
/// `find_managed_onnx_runtime`). Counts storage-tree reads so a negative-control
/// test can assert a pre-set ORT_DYLIB_PATH short-circuits the resolver.
#[cfg(test)]
pub(crate) static MANAGED_ORT_PROBE_READS: AtomicUsize = AtomicUsize::new(0);

/// Platform library filename for the plugin-managed ONNX Runtime.
///
/// Mirrors `ORT_PLATFORM_MAP` in packages/aft-bridge/src/onnx-runtime.ts. A
/// layout change on either side must update both — the plugin downloads the
/// runtime into `<storage_dir>/onnxruntime/<version>/` and this resolver must
/// find it at the same path.
#[cfg(target_os = "linux")]
pub(crate) const MANAGED_ORT_LIB_NAME: &str = "libonnxruntime.so";
#[cfg(target_os = "macos")]
pub(crate) const MANAGED_ORT_LIB_NAME: &str = "libonnxruntime.dylib";
#[cfg(target_os = "windows")]
pub(crate) const MANAGED_ORT_LIB_NAME: &str = "onnxruntime.dll";

/// Minimum managed ONNX Runtime minor version this resolver will accept.
///
/// Mirrors the `REQUIRED_ORT_MIN_MINOR` floor in onnx-runtime.ts and the 1.20
/// floor `pre_validate_onnx_runtime` enforces. A managed install below this
/// would be handed to ort and rejected there, so the resolver must skip it.
const MANAGED_ORT_MIN_MINOR: u32 = 20;

/// Resolve a managed runtime at startup, unless the caller supplied a path.
/// The service keeps the pinned path in process state so later discovery can
/// replace it without changing the environment. Standalone callers still set
/// `ORT_DYLIB_PATH` here and must call before spawning model workers.
pub fn resolve_managed_onnx_runtime(storage_dir: &Path) {
    // Record the operator's value (if any) before this function can export its
    // own: only a value present at spawn may bypass the library pin.
    crate::ort_pin::capture_spawn_ort_dylib_path();
    crate::ort_pin::register_managed_storage_dir(storage_dir);
    if onnx_runtime_override_configured_with(|name| std::env::var_os(name)) {
        return;
    }
    let supervised = ort_pin::pinned_runtime_required();
    let path = if supervised {
        RuntimeStorage::for_route(storage_dir).discover(find_pinned_managed_onnx_runtime)
    } else {
        find_managed_with(storage_dir, false)
    };
    let Some(lib_path) = path else {
        return;
    };
    slog_info!(
        "using plugin-managed ONNX Runtime at {}",
        lib_path.display()
    );
    if supervised {
        *LATE_ONNX_RUNTIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(lib_path);
    } else {
        std::env::set_var("ORT_DYLIB_PATH", &lib_path);
    }
}

pub(crate) fn onnx_runtime_override_configured_with(
    lookup: impl FnOnce(&str) -> Option<std::ffi::OsString>,
) -> bool {
    lookup("ORT_DYLIB_PATH").is_some_and(|value| !value.is_empty())
}

/// Build stage reported while the semantic build waits for the plugin to finish
/// downloading ONNX Runtime. Status readers (the plugin sidebar, `/aft-status`,
/// the `aft_search` disclosure) key on this word to say "waiting for the
/// download" instead of "ONNX Runtime missing".
pub const WAITING_FOR_ONNX_RUNTIME_DOWNLOAD_STAGE: &str = "waiting_for_onnx_runtime_download";
pub(crate) const WAITING_FOR_RUNTIME: &str = "waiting for the ONNX Runtime download to finish";

/// Lock file the plugin's downloader holds for the whole install
/// (`ONNX_LOCK_FILE` in packages/aft-bridge/src/onnx-runtime.ts). It lives in
/// `<storage_dir>/onnxruntime/` and holds the owner's pid on its first line.
pub(crate) const ONNX_INSTALL_LOCK_FILE: &str = super::LOCK_NAME;

/// The marker written by both downloaders after staging a managed version.
pub const MANAGED_RUNTIME_MARKER: &str = super::publish::INSTALL_META;

/// Run cache maintenance without racing either the native or plugin installer.
/// `None` means the installer lock is held by another process.
pub fn with_install_lock<T>(base: &Path, work: impl FnOnce() -> T) -> std::io::Result<Option<T>> {
    let Some(_guard) = super::lock::InstallLock::try_claim(&base.join(ONNX_INSTALL_LOCK_FILE))?
    else {
        return Ok(None);
    };
    Ok(Some(work()))
}

/// Stop reporting old locks as downloads: the installer may have hung or its
/// PID may have been reused. This is a status cutoff, not permission to take
/// over a lock that still names a live process.
pub(crate) const ONNX_INSTALL_LOCK_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// True while an installer is installing ONNX Runtime into this storage
/// directory: the install lock exists, its owner is still running, and it is
/// younger than `ONNX_INSTALL_LOCK_MAX_AGE`.
///
/// The service and the bridge use the same lock, so a process can detect a
/// download whether AFT or a plugin started it.
pub fn onnx_runtime_download_in_progress(storage_dir: &Path) -> bool {
    let lock_path = storage_dir.join("onnxruntime").join(ONNX_INSTALL_LOCK_FILE);
    let Ok(contents) = fs::read_to_string(&lock_path) else {
        return false;
    };
    let fresh = fs::metadata(&lock_path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ONNX_INSTALL_LOCK_MAX_AGE);
    if !fresh {
        return false;
    }
    contents
        .lines()
        .next()
        .and_then(|line| line.trim().parse::<u32>().ok())
        .is_some_and(fs_lock::process_alive)
}

/// A managed runtime found after this process started, used when the process
/// environment names none.
///
/// The bridge sets `ORT_DYLIB_PATH` when it spawns the daemon, but only once the
/// plugin's download has finished. A daemon spawned while the download was
/// still running has no path, and setting the environment variable now would
/// race every other thread that reads the environment. The path is kept here
/// instead and handed to `ort` directly by `pre_validate_onnx_runtime`.
static LATE_ONNX_RUNTIME: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Pick up a runtime the plugin published after this process started, so the
/// next load attempt uses it.
fn adopt_late_managed_onnx_runtime(lib_path: &Path) {
    let mut late = LATE_ONNX_RUNTIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if late.as_deref() != Some(lib_path) {
        slog_info!(
            "ONNX Runtime published at {} after startup; retrying the semantic backend with it",
            lib_path.display()
        );
        *late = Some(lib_path.to_path_buf());
    }
}

/// Where a semantic build that failed for want of ONNX Runtime stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LateOnnxRuntime {
    /// An installer has published a runtime since this process started; the
    /// next load attempt uses it.
    Published(PathBuf),
    /// An installer is still downloading one; waiting is the right response.
    Downloading,
    /// No runtime is coming: none was published and no download is running,
    /// or `ORT_DYLIB_PATH` names a library explicitly and a download cannot
    /// change what that path points at.
    Absent,
}

/// Classify a missing ONNX Runtime for a build that just failed with
/// `ONNX_RUNTIME_MISSING_PREFIX`, adopting a published runtime for the next
/// load attempt. An explicit `ORT_DYLIB_PATH` is the caller's choice and is
/// never replaced.
pub fn late_onnx_runtime(storage_dir: &Path) -> LateOnnxRuntime {
    late_onnx_runtime_for_backend(storage_dir, false)
}

pub(crate) fn late_onnx_runtime_for_backend(
    storage_dir: &Path,
    enabled_native_backend: bool,
) -> LateOnnxRuntime {
    crate::ort_pin::register_managed_storage_dir(storage_dir);
    let explicit = ort_pin::capture_spawn_ort_dylib_path().is_some()
        || onnx_runtime_override_configured_with(|name| std::env::var_os(name));
    let supervised = ort_pin::pinned_runtime_required();
    let roots = RuntimeStorage::for_route(storage_dir);
    let state = classify_with(
        storage_dir,
        explicit,
        || roots.discover(|root| find_managed_with(root, supervised)),
        || {
            (super::eligible(supervised, enabled_native_backend, explicit)
                && super::ensure_background(roots.install_root()))
                || roots
                    .module_fallback()
                    .is_some_and(onnx_runtime_download_in_progress)
        },
    );
    if let LateOnnxRuntime::Published(path) = &state {
        adopt_late_managed_onnx_runtime(path);
    }
    state
}

/// The discovery half of `late_onnx_runtime`. A published runtime wins
/// over a download still marked in progress: the installer publishes before it
/// releases its lock, so seeing both means the download has in fact finished.
#[cfg(test)]
pub(crate) fn classify_late_onnx_runtime(
    storage_dir: &Path,
    explicit_override: bool,
) -> LateOnnxRuntime {
    classify_with(
        storage_dir,
        explicit_override,
        || find_managed_with(storage_dir, false),
        || false,
    )
}

pub(super) fn classify_with(
    storage_dir: &Path,
    explicit_override: bool,
    find: impl FnOnce() -> Option<PathBuf>,
    start: impl FnOnce() -> bool,
) -> LateOnnxRuntime {
    if explicit_override {
        return LateOnnxRuntime::Absent;
    }
    if let Some(path) = find() {
        return LateOnnxRuntime::Published(path);
    }
    if start() || onnx_runtime_download_in_progress(storage_dir) {
        return LateOnnxRuntime::Downloading;
    }
    LateOnnxRuntime::Absent
}

/// Stop the background installer at service drain without waiting for it.
pub fn cancel_onnx_runtime_install() {
    super::cancel();
}

/// Register the service's own storage before it serves routes. Its native
/// runtime is shared even when a route has a different storage directory.
pub fn set_onnx_runtime_install_storage(storage: &Path) {
    super::set_module_storage(storage);
}

/// The runtime library the next load attempt uses: the process environment
/// first, then a runtime adopted after startup.
pub(crate) fn effective_onnx_runtime_path() -> Option<String> {
    if let Some(path) = std::env::var("ORT_DYLIB_PATH")
        .ok()
        .filter(|value| !value.is_empty())
    {
        return Some(path);
    }
    LATE_ONNX_RUNTIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
}

/// Find the highest compatible managed ONNX Runtime library under
/// `<storage_dir>/onnxruntime/`, or None when absent/incompatible.
///
/// Mirrors the plugin's `resolveCachedOnnxRuntimeDir`: the library may live at
/// the version root (the plugin's own flattened install) or under a `lib/`
/// subdir (manual Microsoft-archive installs).
#[cfg(test)]
pub(crate) fn find_managed_onnx_runtime(storage_dir: &Path) -> Option<PathBuf> {
    find_managed_with(storage_dir, false)
}

pub(super) fn find_pinned_managed_onnx_runtime(storage_dir: &Path) -> Option<PathBuf> {
    find_managed_with(storage_dir, true)
}

fn find_managed_with(storage_dir: &Path, require_pin: bool) -> Option<PathBuf> {
    find_compatible(storage_dir, |path| !require_pin || accepted_hash(path))
}

pub(super) fn find_compatible(
    storage_dir: &Path,
    usable: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let base = storage_dir.join("onnxruntime");
    let entries = std::fs::read_dir(&base).ok()?;
    #[cfg(test)]
    {
        // Test-only probe: counts how many times the resolver actually reads
        // the storage tree. Lets a negative-control test assert that a pre-set
        // ORT_DYLIB_PATH short-circuits the resolver without touching the tree.
        MANAGED_ORT_PROBE_READS.fetch_add(1, Ordering::Relaxed);
    }
    let mut versions = entries
        .flatten()
        .filter_map(|entry| {
            let version = parse_managed_ort_version(&entry.file_name().to_string_lossy())?;
            (version.0 == 1 && version.1 >= MANAGED_ORT_MIN_MINOR).then(|| (version, entry.path()))
        })
        .filter(|(_, path)| path.is_dir())
        .collect::<Vec<_>>();
    // Newest first, and stop at the first usable one: `usable` may read a
    // whole library to hash it. The path breaks ties between two spellings of
    // one version.
    versions.sort_by(|a, b| b.cmp(a));
    versions
        .iter()
        .find_map(|(_, path)| managed_ort_lib_in_version_dir(path, &usable))
}

/// Locate the library file inside one `<version>` directory, preferring the
/// version root over a `lib/` subdir (mirrors `resolveCachedOnnxRuntimeDir`).
fn managed_ort_lib_in_version_dir(
    version_dir: &Path,
    usable: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let root = version_dir.join(MANAGED_ORT_LIB_NAME);
    if root.is_file() && usable(&root) {
        return Some(root);
    }
    let lib_subdir = version_dir.join("lib").join(MANAGED_ORT_LIB_NAME);
    if lib_subdir.is_file() && usable(&lib_subdir) {
        return Some(lib_subdir);
    }
    None
}

pub(super) fn accepted_hash(path: &Path) -> bool {
    let Ok(hash) = ort_pin::sha256_file(path) else {
        return false;
    };
    if ort_pin::PINNED_ORT_LIBRARIES
        .iter()
        .any(|pin| pin.sha256 == hash)
    {
        return true;
    }
    static REPORTED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    if REPORTED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_owned())
    {
        tracing::warn!(path = %path.display(), "Managed ONNX Runtime library hash not accepted");
    }
    false
}

/// Parse a `major.minor.patch` triple from a version directory name. Returns
/// None for anything that is not exactly a three-part numeric version (so
/// non-version dirs and malformed names are ignored).
pub(crate) fn parse_managed_ort_version(name: &str) -> Option<(u32, u32, u32)> {
    let mut parts = name.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    // Reject trailing junk like "1.24.4.tmp" or "1.24.4.5".
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

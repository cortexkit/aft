//! Background provisioning of the native runtime, shared with the bridge.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;
use reqwest::Url;

use crate::data_layer::checkout::disk_retry::SharedCacheDiskRetry;
use crate::ort_pin::PINNED_ORT_LIBRARIES;

mod http;
mod lock;
pub(crate) mod managed;
mod publish;
mod zip_entry;

#[cfg(test)]
mod tests;

pub(crate) use lock::NAME as LOCK_NAME;

const MAX_RETRIES: u32 = 6;
static DRAINING: AtomicBool = AtomicBool::new(false);
static MODULE_STORAGE: OnceLock<PathBuf> = OnceLock::new();
static WORKER: Mutex<Worker> = Mutex::new(Worker {
    started: false,
    active: false,
});

struct Worker {
    started: bool,
    active: bool,
}

impl Worker {
    fn ensure_started(&mut self, spawn: impl FnOnce() -> bool) -> bool {
        if !self.started {
            self.started = true;
            self.active = spawn();
        }
        self.active
    }
}

#[derive(Clone, Copy)]
struct RuntimeStorage<'a> {
    route: &'a Path,
    module: Option<&'a Path>,
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn pinned_scan_runtime(
    storage: &Path,
) -> Result<Option<PathBuf>, aft_documents::process::ScanUnavailable> {
    pinned_scan_runtime_with(
        RuntimeStorage::for_route(storage),
        crate::ort_pin::capture_spawn_ort_dylib_path().map(Path::new),
        managed::accepted_hash,
        managed::find_pinned_managed_onnx_runtime,
        ensure_background,
    )
}

#[cfg(any(target_os = "linux", windows))]
fn pinned_scan_runtime_with(
    roots: RuntimeStorage<'_>,
    override_path: Option<&Path>,
    accepted: impl FnOnce(&Path) -> bool,
    find: impl Fn(&Path) -> Option<PathBuf>,
    start: impl FnOnce(&Path) -> bool,
) -> Result<Option<PathBuf>, aft_documents::process::ScanUnavailable> {
    use aft_documents::process::ScanUnavailable;

    if let Some(path) = override_path {
        return accepted(path)
            .then(|| Some(path.to_owned()))
            .ok_or(ScanUnavailable::ForeignRuntime);
    }
    if let Some(path) = roots.discover(&find) {
        return Ok(Some(path));
    }
    if start(roots.install_root())
        || managed::onnx_runtime_download_in_progress(roots.route)
        || roots
            .module_fallback()
            .is_some_and(managed::onnx_runtime_download_in_progress)
    {
        return Ok(None);
    }
    // The installer can publish between the first lookup and checking its status.
    roots
        .discover(find)
        .map(Some)
        .ok_or(ScanUnavailable::Network)
}

impl<'a> RuntimeStorage<'a> {
    fn for_route(route: &'a Path) -> Self {
        Self {
            route,
            module: MODULE_STORAGE.get().map(PathBuf::as_path),
        }
    }

    fn install_root(self) -> &'a Path {
        self.module.unwrap_or(self.route)
    }

    fn module_fallback(self) -> Option<&'a Path> {
        self.module.filter(|module| *module != self.route)
    }

    fn discover(self, find: impl Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
        find(self.route).or_else(|| self.module_fallback().and_then(find))
    }
}

fn set_module_storage(storage: &Path) {
    if crate::ort_pin::pinned_runtime_required() {
        crate::ort_pin::register_managed_storage_dir(storage);
        let _ = MODULE_STORAGE.set(storage.to_owned());
    }
}

#[derive(Clone, Copy)]
struct Pin {
    version: &'static str,
    entry: &'static str,
    sha256: &'static str,
}

impl Pin {
    fn lib(self) -> &'static str {
        self.entry.rsplit('/').next().unwrap()
    }
}

pub(super) fn download_version() -> &'static str {
    PINNED_ORT_LIBRARIES
        .iter()
        .filter(|pin| pin.asset.ends_with(".nupkg"))
        .next_back()
        .expect("at least one NuGet library must be pinned")
        .version
}

fn platform_pin(os: &str, arch: &str) -> Option<Pin> {
    let os = match os {
        "macos" => "osx",
        "linux" => "linux",
        "windows" => "win",
        _ => return None,
    };
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let rid = format!("{os}-{arch}");
    let version = download_version();
    PINNED_ORT_LIBRARIES
        .iter()
        .find(|pin| {
            pin.version == version
                && pin.asset.ends_with(".nupkg")
                && pin.library.split('/').nth(1) == Some(rid.as_str())
        })
        .map(|pin| Pin {
            version,
            entry: pin.library,
            sha256: pin.sha256,
        })
}

fn package_url(pin: Pin) -> Url {
    Url::parse(&format!("https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/{v}/microsoft.ml.onnxruntime.{v}.nupkg", v = pin.version))
        .expect("the pinned NuGet URL is valid")
}

pub(crate) fn eligible(
    supervised: bool,
    enabled_native_backend: bool,
    spawn_override: bool,
) -> bool {
    supervised && enabled_native_backend && !spawn_override
}

/// Called only after automatic discovery found no usable runtime. Keep the
/// worker lock through spawn so callers see the install before its file lock.
pub(crate) fn ensure_background(storage: &Path) -> bool {
    if draining() {
        return false;
    }
    let Some(pin) = platform_pin(std::env::consts::OS, std::env::consts::ARCH) else {
        return false;
    };
    WORKER.lock().ensure_started(|| {
        let storage = storage.to_owned();
        match std::thread::Builder::new()
            .name("aft-ort-install".into())
            .spawn(move || {
                let _active = Active;
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(run(&storage, pin)),
                    Err(error) => log_failure(&error, 1),
                }
            }) {
            Ok(_) => true,
            Err(error) => {
                log_failure(&error, 1);
                false
            }
        }
    })
}

struct Active;

impl Drop for Active {
    fn drop(&mut self) {
        WORKER.lock().active = false;
    }
}

pub(crate) fn cancel() {
    DRAINING.store(true, Ordering::Release);
}

fn draining() -> bool {
    DRAINING.load(Ordering::Acquire)
}

async fn run(storage: &Path, pin: Pin) {
    let base = storage.join("onnxruntime");
    let mut disk = SharedCacheDiskRetry::default();
    for attempt in 0..=MAX_RETRIES {
        if draining() {
            return;
        }
        let before = crate::disk_full::volume_space(storage);
        let usable = || managed::find_pinned_managed_onnx_runtime(storage).is_some();
        let result = match http::client() {
            Ok(client) => {
                publish::install(&base, pin, &client, package_url(pin), usable, draining).await
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(Some(bytes)) => {
                tracing::info!(
                    version = pin.version,
                    downloaded_bytes = bytes,
                    "ONNX Runtime installed"
                );
                return;
            }
            Ok(None) => return,
            Err(_) if draining() => return,
            Err(error) => {
                log_failure(&error, attempt + 1);
                if attempt == MAX_RETRIES {
                    return;
                }
                if crate::disk_full::is_disk_full(&error) {
                    disk.failed(before, crate::disk_full::volume_space(storage));
                    while !disk.ready(crate::disk_full::volume_space(storage)) {
                        if publish::interruptible_sleep(Duration::from_secs(1), &draining)
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    continue;
                }
            }
        }
        let wait = Duration::from_secs((60 << attempt).min(3600));
        if publish::interruptible_sleep(wait, &draining).await.is_err() {
            return;
        }
    }
}

fn log_failure(error: &io::Error, attempt: u32) {
    tracing::warn!(attempt = attempt, error = %error, "ONNX Runtime install failed");
}

fn check_cancel(cancelled: impl FnOnce() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::from(io::ErrorKind::Interrupted))
    } else {
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn private_file(path: &Path, read: bool) -> io::Result<File> {
    aft_base::private_storage::options()
        .create_new(true)
        .write(true)
        .read(read)
        .open(path)
}

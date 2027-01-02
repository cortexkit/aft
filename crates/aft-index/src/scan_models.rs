//! Assets prepared by the caller, not by the confined scan recogniser.
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use aft_documents::process::{PortableModels, PortablePaths, ScanUnavailable};
use sha2::{Digest, Sha256};

use crate::model_download::{
    download_snapshot, snapshot_dir, DownloadError, Snapshot, SnapshotFile,
};
use crate::ort_pin::OrtLoadAuthorization;
use crate::search_state::rerank::onnx::PinnedFile;

// Official Hugging Face model tree metadata at each commit gives the ONNX
// sizes and LFS SHA-256 values. The character list is PostProcess.character_dict
// in the recogniser's inference.yml, hashed from that commit's raw file.
const DET: Snapshot<'static> = Snapshot {
    name: "PP-OCRv6 small detection",
    repo: "PaddlePaddle/PP-OCRv6_small_det_onnx",
    commit: "28fe5895c24fd108c19eb3e8479f4ab385fbfc62",
    files: &[file(
        "inference.onnx",
        9_880_512,
        "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e",
    )],
};

const REC: Snapshot<'static> = Snapshot {
    name: "PP-OCRv6 small recognition",
    repo: "PaddlePaddle/PP-OCRv6_small_rec_onnx",
    commit: "b8f84f0b80c529de40b4fbb3544b84fa7233a513",
    files: &[
        file(
            "inference.onnx",
            21_159_378,
            "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634",
        ),
        file(
            "inference.yml",
            150_579,
            "ab078671bb49f06228eadccd34f1bb501e157f7a047095ffb943ba81512c77d1",
        ),
    ],
};

const ORIENTATION: Snapshot<'static> = Snapshot {
    name: "PP-LCNet document orientation",
    repo: "PaddlePaddle/PP-LCNet_x1_0_doc_ori_onnx",
    commit: "7330ab7039123e46af2dc03154b9969aa412c61d",
    files: &[file(
        "inference.onnx",
        6_788_069,
        "af9a0a4f317ff0709ce752067807f819cb15d883f8ecad89f28df1c6ee2d9c92",
    )],
};

const fn file(path: &'static str, size: u64, sha256: &'static str) -> SnapshotFile {
    SnapshotFile {
        pin: PinnedFile { path, sha256 },
        bytes: Some(size),
    }
}

fn read_verified(path: &Path, file: SnapshotFile) -> io::Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let fd = options.open(path)?;
    let metadata = fd.metadata()?;
    let size = file.bytes.unwrap();
    if !metadata.is_file() || metadata.len() != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    io::Read::take(fd, size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size || format!("{:x}", Sha256::digest(&bytes)) != file.pin.sha256 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// Whether every file of `model` is here with its exact bytes. A damaged one is
/// removed, so that the download replaces it.
fn is_complete(cache: &Path, model: &Snapshot<'_>) -> Result<bool, ScanUnavailable> {
    let root = snapshot_dir(cache, model.repo, model.commit);
    let mut complete = true;
    for &file in model.files {
        let path = root.join(file.pin.path);
        match read_verified(&path, file) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => complete = false,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                aft_db::root_cache::prepare_third_party_cache_dir(&root)
                    .map_err(|_| ScanUnavailable::Cache)?;
                std::fs::remove_file(path).map_err(|_| ScanUnavailable::Cache)?;
                complete = false;
            }
            Err(_) => return Err(ScanUnavailable::Cache),
        }
    }
    Ok(complete)
}

fn download_all(cache: &Path) -> Result<(), ScanUnavailable> {
    for model in [&DET, &REC, &ORIENTATION] {
        if !is_complete(cache, model)? {
            download_snapshot(model, cache, None).map_err(|error| match error {
                DownloadError::Cache(_) => ScanUnavailable::Cache,
                DownloadError::Disk(_) => ScanUnavailable::Disk,
                DownloadError::Network(_) => {
                    tracing::warn!("The scan-reading model download failed");
                    ScanUnavailable::Network
                }
            })?;
        }
    }
    tracing::info!("The scan-reading model download finished");
    Ok(())
}

const RETRY_DOWNLOAD_AFTER: Duration = Duration::from_secs(30);

/// Model caches with a download, and how the last one of each ended.
#[derive(Default)]
struct Downloads(Mutex<HashMap<PathBuf, Download>>);

enum Download {
    Running,
    Failed(Instant, ScanUnavailable),
}

impl Downloads {
    /// `Ok(true)` once the models are here. All pages share one scan worker, so
    /// it never waits for the network: a missing model starts one download per
    /// cache beside it, and until that ends the answer is `Ok(false)`.
    fn ready(
        &'static self,
        cache: &Path,
        complete: impl FnOnce() -> Result<bool, ScanUnavailable>,
        download: impl FnOnce() -> Result<(), ScanUnavailable> + Send + 'static,
    ) -> Result<bool, ScanUnavailable> {
        match self.0.lock().unwrap().get(cache) {
            Some(Download::Running) => return Ok(false),
            Some(Download::Failed(when, reason)) if when.elapsed() < RETRY_DOWNLOAD_AFTER => {
                return Err(*reason);
            }
            _ => {}
        }
        if complete()? {
            self.0.lock().unwrap().remove(cache);
            return Ok(true);
        }
        if let Some(Download::Running) = self
            .0
            .lock()
            .unwrap()
            .insert(cache.to_owned(), Download::Running)
        {
            return Ok(false);
        }
        // Also ends the entry when the thread can't start or panics.
        let ending = Ending {
            downloads: self,
            cache: cache.to_owned(),
            result: Err(ScanUnavailable::Cache),
        };
        std::thread::Builder::new()
            .name("scan-model-download".into())
            .spawn(move || {
                // The whole value, or the closure would copy only its `result`.
                let mut ending = ending;
                ending.result = download();
            })
            .map_err(|_| ScanUnavailable::Cache)?;
        Ok(false)
    }
}

struct Ending {
    downloads: &'static Downloads,
    cache: PathBuf,
    result: Result<(), ScanUnavailable>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        let mut downloads = self.downloads.0.lock().unwrap();
        match self.result {
            Ok(()) => downloads.remove(&self.cache),
            Err(reason) => downloads.insert(
                std::mem::take(&mut self.cache),
                Download::Failed(Instant::now(), reason),
            ),
        };
    }
}

/// The recogniser's files, or `None` while AFT still installs or downloads them.
pub fn prepare(storage: &Path) -> Result<Option<PortablePaths>, ScanUnavailable> {
    static DOWNLOADS: LazyLock<Downloads> = LazyLock::new(Downloads::default);
    // Check before spending any network or disk on models this AFT can't use.
    let Some(runtime) = crate::ort_install::pinned_scan_runtime(storage)? else {
        return Ok(None);
    };
    let runtime = std::path::absolute(runtime).map_err(|_| ScanUnavailable::Runtime)?;
    // Put these snapshots beside AFT's own search model, so the existing local
    // model cleanup removes both, even if document text uses a separate volume.
    let cache =
        std::path::absolute(storage.join("semantic/models")).map_err(|_| ScanUnavailable::Cache)?;
    let target = cache.clone();
    let ready = DOWNLOADS.ready(
        &cache,
        || {
            Ok(is_complete(&cache, &DET)?
                && is_complete(&cache, &REC)?
                && is_complete(&cache, &ORIENTATION)?)
        },
        move || download_all(&target),
    )?;
    let path = |model: &Snapshot<'_>, i: usize| {
        snapshot_dir(&cache, model.repo, model.commit).join(model.files[i].pin.path)
    };
    Ok(ready.then(|| PortablePaths {
        runtime,
        detection: path(&DET, 0),
        recognition: path(&REC, 0),
        dictionary: path(&REC, 1),
        orientation: path(&ORIENTATION, 0),
    }))
}

/// Called by the child itself. It must load the same opened library the pin
/// checked, and give the model parser the exact bytes whose hashes matched.
#[doc(hidden)]
pub fn open_for_child(paths: &PortablePaths) -> Option<PortableModels> {
    let models = PortableModels {
        detection: read_verified(&paths.detection, DET.files[0]).ok()?,
        recognition: read_verified(&paths.recognition, REC.files[0]).ok()?,
        dictionary: read_verified(&paths.dictionary, REC.files[1]).ok()?,
        orientation: read_verified(&paths.orientation, ORIENTATION.files[0]).ok()?,
    };
    crate::ort_pin::load_authorized_with(
        |candidate| {
            let library = crate::ort_pin::open_onnx_runtime_for_load(candidate)?;
            if matches!(library.authorization(), OrtLoadAuthorization::Pinned { .. }) {
                Ok(library)
            } else {
                Err("scan runtime is not pinned".into())
            }
        },
        Some(paths.runtime.as_os_str()),
        || {},
        |path| {
            let path = path.ok_or_else(|| "scan runtime is not pinned".to_string())?;
            ort::init_from(path)
                .map(|builder| {
                    builder.with_telemetry(false).commit();
                })
                .map_err(|_| "scan runtime could not load".into())
        },
    )
    .ok()?;
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn scan_model_download_runs_once_beside_the_scan_worker() {
        static DOWNLOADS: LazyLock<Downloads> = LazyLock::new(Downloads::default);
        let cache = Path::new("made-up/models");
        let (release, released) = mpsc::channel();
        let first = DOWNLOADS.ready(
            cache,
            || Ok(false),
            move || {
                released.recv().unwrap();
                Ok(())
            },
        );
        assert_eq!(first, Ok(false));
        let other = Path::new("made-up/installed");
        let unexpected = || panic!("no second download, and no look at a cache that is filling");
        assert_eq!(DOWNLOADS.ready(other, || Ok(true), unexpected), Ok(true));
        let filling = DOWNLOADS.ready(cache, || panic!("the cache is filling"), unexpected);
        assert_eq!(filling, Ok(false));

        release.send(()).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while DOWNLOADS.0.lock().unwrap().contains_key(cache) {
            assert!(
                Instant::now() < end,
                "the finished download is still listed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(DOWNLOADS.ready(cache, || Ok(true), unexpected), Ok(true));
    }

    #[test]
    fn scan_model_download_failures_are_reported_and_a_panic_ends_the_wait() {
        static DOWNLOADS: LazyLock<Downloads> = LazyLock::new(Downloads::default);
        let ended = |cache: &Path| {
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                match DOWNLOADS.ready(cache, || Ok(false), || panic!("no retry yet")) {
                    Ok(false) => assert!(Instant::now() < end, "the download never ended"),
                    other => return other,
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let offline = Path::new("made-up/offline");
        let started = DOWNLOADS.ready(offline, || Ok(false), || Err(ScanUnavailable::Network));
        assert_eq!(started, Ok(false));
        assert_eq!(ended(offline), Err(ScanUnavailable::Network));
        let broken = Path::new("made-up/broken");
        let started = DOWNLOADS.ready(broken, || Ok(false), || panic!("injected download panic"));
        assert_eq!(started, Ok(false));
        assert_eq!(ended(broken), Err(ScanUnavailable::Cache));
    }
}

//! Assets prepared by the caller, not by the confined scan recogniser.
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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

fn provision(
    cache: &Path,
    model: &Snapshot<'_>,
    endpoint: Option<&str>,
) -> Result<PathBuf, ScanUnavailable> {
    let root = snapshot_dir(cache, model.repo, model.commit);
    let mut missing = false;
    for &file in model.files {
        let path = root.join(file.pin.path);
        match read_verified(&path, file) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing = true,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                aft_db::root_cache::prepare_third_party_cache_dir(&root)
                    .map_err(|_| ScanUnavailable::Cache)?;
                std::fs::remove_file(path).map_err(|_| ScanUnavailable::Cache)?;
                missing = true;
            }
            Err(_) => return Err(ScanUnavailable::Cache),
        }
    }
    if missing {
        download_snapshot(model, cache, endpoint).map_err(|error| match error {
            DownloadError::Cache(_) => ScanUnavailable::Cache,
            DownloadError::Disk(_) => ScanUnavailable::Disk,
            DownloadError::Network(_) => ScanUnavailable::Network,
        })?;
    }
    Ok(root)
}

pub fn prepare(storage: &Path) -> Result<PortablePaths, ScanUnavailable> {
    // Check before spending any network or disk on models this AFT can't use.
    let runtime =
        crate::ort_install::pinned_scan_runtime(storage).ok_or(ScanUnavailable::Runtime)?;
    // Put these snapshots beside AFT's own search model, so the existing local
    // model cleanup removes both, even if document text uses a separate volume.
    let cache = storage.join("semantic/models");
    static LAST_DOWNLOAD_FAILURE: Mutex<Option<(PathBuf, Instant, ScanUnavailable)>> =
        Mutex::new(None);
    if let Some((_, _, reason)) = LAST_DOWNLOAD_FAILURE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(root, when, _)| root == &cache && when.elapsed() < Duration::from_secs(30))
    {
        return Err(*reason);
    }
    let provision_all = || {
        let runtime = std::path::absolute(runtime).map_err(|_| ScanUnavailable::Runtime)?;
        let cache = std::path::absolute(&cache).map_err(|_| ScanUnavailable::Cache)?;
        let det = provision(&cache, &DET, None)?;
        let rec = provision(&cache, &REC, None)?;
        Ok(PortablePaths {
            runtime,
            detection: det.join(DET.files[0].pin.path),
            recognition: rec.join(REC.files[0].pin.path),
            dictionary: rec.join(REC.files[1].pin.path),
            orientation: None,
        })
    };
    let result = provision_all();
    if let Err(reason) = result.as_ref() {
        *LAST_DOWNLOAD_FAILURE.lock().unwrap() = Some((cache, Instant::now(), *reason));
    }
    result
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn prepare_orientation_for_measurement(storage: &Path) -> Result<PathBuf, ScanUnavailable> {
    let cache =
        std::path::absolute(storage.join("semantic/models")).map_err(|_| ScanUnavailable::Cache)?;
    Ok(provision(&cache, &ORIENTATION, None)?.join(ORIENTATION.files[0].pin.path))
}

/// Called by the child itself. It must load the same opened library the pin
/// checked, and give the model parser the exact bytes whose hashes matched.
#[doc(hidden)]
pub fn open_for_child(paths: &PortablePaths) -> Option<PortableModels> {
    let models = PortableModels {
        detection: read_verified(&paths.detection, DET.files[0]).ok()?,
        recognition: read_verified(&paths.recognition, REC.files[0]).ok()?,
        dictionary: read_verified(&paths.dictionary, REC.files[1]).ok()?,
        orientation: paths
            .orientation
            .as_ref()
            .map(|path| read_verified(path, ORIENTATION.files[0]))
            .transpose()
            .ok()?,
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

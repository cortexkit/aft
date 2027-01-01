//! Downloads the pinned files of a local model from Hugging Face, over the same
//! TLS settings as AFT's other connections, so it also works behind a company
//! proxy with a certificate of its own.
//!
//! The files go into the folders the `hf-hub` crate uses
//! (`models--<org>--<repo>/snapshots/<commit>/`), where earlier versions of AFT
//! downloaded them with that crate. Until a file is complete and its hash
//! matches, it stays in the `blobs` folder beside them, named after the hash it
//! must have. The next download continues such a part instead of starting again.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, Response, StatusCode};

use crate::fs_lock::AdvisoryLockGuard;
use crate::search_state::rerank::onnx::{pinned_files, sha256_file, AllowedModel, PinnedFile};
use crate::semantic_index::render_error_source_chain;
use crate::slog_info;

const HUGGING_FACE: &str = "https://huggingface.co";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server may send nothing. A limit for the whole transfer would
/// cut off large models on slow lines.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) struct SnapshotFile {
    pub pin: PinnedFile,
    pub bytes: Option<u64>,
}

pub(crate) struct Snapshot<'a> {
    pub name: &'static str,
    pub repo: &'static str,
    pub commit: &'static str,
    pub files: &'a [SnapshotFile],
}

pub(crate) fn snapshot_dir(cache_dir: &Path, repo: &str, commit: &str) -> PathBuf {
    cache_dir
        .join(format!("models--{}", repo.replace('/', "--")))
        .join("snapshots")
        .join(commit)
}

pub(crate) enum DownloadError {
    Cache(String),
    Network(String),
    Disk(String),
}

impl DownloadError {
    fn message(self) -> String {
        match self {
            Self::Cache(s) | Self::Network(s) | Self::Disk(s) => s,
        }
    }

    fn write(error: io::Error, detail: impl FnOnce(io::Error) -> String) -> Self {
        if aft_base::disk_full::is_disk_full(&error) {
            Self::Disk(detail(error))
        } else {
            Self::Cache(detail(error))
        }
    }

    fn context(self, name: &str) -> Self {
        let add = |error| format!("failed to download {name}: {error}");
        match self {
            Self::Cache(s) => Self::Cache(add(s)),
            Self::Network(s) => Self::Network(add(s)),
            Self::Disk(s) => Self::Disk(add(s)),
        }
    }
}

/// Download every file of `model` that its snapshot folder under `cache_dir`
/// doesn't have. `endpoint` replaces the Hugging Face address; only tests set it.
pub(crate) fn download_pinned_files(
    model: &AllowedModel,
    cache_dir: &Path,
    endpoint: Option<&str>,
) -> Result<(), String> {
    let files: Vec<_> = pinned_files(model)
        .into_iter()
        .map(|pin| SnapshotFile { pin, bytes: None })
        .collect();
    download_snapshot(
        &Snapshot {
            name: model.name,
            repo: model.repo,
            commit: model.commit,
            files: &files,
        },
        cache_dir,
        endpoint,
    )
    .map_err(DownloadError::message)
}

pub(crate) fn download_snapshot(
    model: &Snapshot<'_>,
    cache_dir: &Path,
    endpoint: Option<&str>,
) -> Result<(), DownloadError> {
    // Refuse before the log line and before any network use if the cache folder
    // is on a volume that isn't there any more.
    aft_db::root_cache::prepare_third_party_cache_dir(cache_dir).map_err(DownloadError::Cache)?;
    slog_info!(
        "downloading {} ({}@{}) to {}",
        model.name,
        model.repo,
        model.commit,
        cache_dir.display()
    );
    let endpoint = endpoint.unwrap_or(HUGGING_FACE);
    // The synchronous callers may already be on Tokio. Run and drop the
    // download runtime on a dedicated thread, not on the caller's runtime.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("aft-model-download".into())
            .spawn_scoped(scope, || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        DownloadError::Cache(format!("start model download runtime: {error}"))
                    })?
                    .block_on(download_missing(model, cache_dir, endpoint))
            })
            .map_err(|error| DownloadError::Cache(format!("start model download thread: {error}")))?
            .join()
            .map_err(|_| DownloadError::Cache("model download thread panicked".into()))?
    })
}

async fn download_missing(
    model: &Snapshot<'_>,
    cache_dir: &Path,
    endpoint: &str,
) -> Result<(), DownloadError> {
    let client = Client::builder()
        .user_agent(concat!("aft/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(SILENCE_TIMEOUT)
        .proxy(aft_base::outbound_proxy::for_reqwest())
        .use_preconfigured_tls(
            crate::platform_tls::client_config().map_err(DownloadError::Network)?,
        )
        .build()
        .map_err(|error| DownloadError::Network(format!("init model download: {error}")))?;
    let snapshot = snapshot_dir(cache_dir, model.repo, model.commit);
    let repo_dir = snapshot.ancestors().nth(2).unwrap_or(cache_dir);
    let blobs = repo_dir.join("blobs");
    for &file in model.files {
        let path = file.pin.path;
        let target = snapshot.join(path);
        create_dir(&blobs)?;
        create_dir(target.parent().unwrap_or(&snapshot))?;
        let url = format!(
            "{endpoint}/{}/resolve/{}/{}",
            model.repo, model.commit, path
        );
        download_file(&client, &url, &file, &blobs, &target)
            .await
            .map_err(|error| error.context(path))?;
    }
    Ok(())
}

/// Create a folder of the cache, but never the cache root itself: if its volume
/// vanished, that would put the model on the main disk.
fn create_dir(path: &Path) -> Result<(), DownloadError> {
    aft_db::root_cache::prepare_third_party_cache_dir(path).map_err(DownloadError::Cache)?;
    std::fs::create_dir_all(path).map_err(|error| {
        DownloadError::write(error, |error| format!("create {}: {error}", path.display()))
    })
}

/// Download `file` to `target`, unless it's there. `target` only ever appears
/// with the pinned content.
async fn download_file(
    client: &Client,
    url: &str,
    file: &SnapshotFile,
    blobs: &Path,
    target: &Path,
) -> Result<(), DownloadError> {
    let disk = |error| {
        DownloadError::write(error, |error| {
            format!("write to {}: {error}", blobs.display())
        })
    };
    let sha256 = file.pin.sha256;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(blobs.join(format!("{sha256}.lock")))
        .map_err(disk)?;
    // Another process may be downloading the same file. It either finishes, and
    // the file is there, or it stops, and this download continues its part.
    lock.lock().map_err(disk)?;
    let _guard = AdvisoryLockGuard::from_locked_file(lock);
    if target.exists() {
        return Ok(());
    }

    let part_path = blobs.join(format!("{sha256}.part"));
    loop {
        let mut part = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part_path)
            .map_err(disk)?;
        let mut start = part.seek(SeekFrom::End(0)).map_err(disk)?;
        if let Some(size) = file.bytes {
            if start > size {
                part.set_len(0).and_then(|()| part.rewind()).map_err(disk)?;
                start = 0;
            }
            if aft_base::disk_full::volume_space(blobs)
                .is_some_and(|space| space.available < size - start)
            {
                return Err(DownloadError::Disk(
                    "not enough disk space for the model".into(),
                ));
            }
        }
        receive(client, url, &mut part, start, file.bytes).await?;
        drop(part);

        let actual = sha256_file(&part_path).map_err(disk)?;
        if actual == sha256 {
            return std::fs::rename(&part_path, target).map_err(disk);
        }
        std::fs::remove_file(&part_path).map_err(disk)?;
        // The part of an earlier download can be damaged, for example by a
        // crash, so that isn't the server's fault: start again from nothing.
        if start == 0 {
            return Err(DownloadError::Network(format!(
                "sha256 is {actual}, expected {sha256}"
            )));
        }
        slog_info!("the part that was already there is damaged, starting again");
    }
}

/// Write the rest of the file to `part`, which already holds the first `start`
/// bytes. The caller checks the content.
async fn receive(
    client: &Client,
    url: &str,
    part: &mut File,
    start: u64,
    size: Option<u64>,
) -> Result<(), DownloadError> {
    // Hugging Face redirects to addresses with a signature in them, which
    // doesn't belong in a log.
    let network = |error: reqwest::Error| {
        DownloadError::Network(render_error_source_chain(&error.without_url()))
    };
    let mut request = client.get(url);
    if start > 0 {
        request = request.header(RANGE, format!("bytes={start}-"));
    }
    let response = request.send().await.map_err(network)?;
    if start > 0 && response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        // Nothing comes after the part, so it is either complete or damaged.
        return Ok(());
    }
    let mut response = response.error_for_status().map_err(network)?;
    let mut written = start;
    if start > 0 && !continues_at(&response, start) {
        if response.status() == StatusCode::PARTIAL_CONTENT {
            return Err(DownloadError::Network(format!(
                "the server sent another part than from byte {start}"
            )));
        }
        // The server ignored the range and sends the whole file.
        part.set_len(0)
            .and_then(|()| part.rewind())
            .map_err(|error| {
                DownloadError::write(error, |error| format!("clear the old part: {error}"))
            })?;
        written = 0;
    }
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        written = written.saturating_add(chunk.len() as u64);
        if size.is_some_and(|size| written > size) {
            return Err(DownloadError::Network(
                "the model download exceeded its pinned size".into(),
            ));
        }
        part.write_all(&chunk).map_err(|error| {
            DownloadError::write(error, |error| format!("write the part: {error}"))
        })?;
    }
    Ok(())
}

fn continues_at(response: &Response, start: u64) -> bool {
    response.status() == StatusCode::PARTIAL_CONTENT
        && response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with(&format!("bytes {start}-")))
}

#[cfg(test)]
#[path = "model_download_tests.rs"]
mod tests;

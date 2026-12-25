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
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, Response, StatusCode};

use crate::fs_lock::AdvisoryLockGuard;
use crate::search_state::rerank::onnx::{
    pinned_files, pinned_snapshot_dir, sha256_file, AllowedModel, PinnedFile,
};
use crate::semantic_index::render_error_source_chain;
use crate::slog_info;

const HUGGING_FACE: &str = "https://huggingface.co";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server may send nothing. A limit for the whole transfer would
/// cut off large models on slow lines.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);

/// Download every file of `model` that its snapshot folder under `cache_dir`
/// doesn't have. `endpoint` replaces the Hugging Face address; only tests set it.
pub(crate) fn download_pinned_files(
    model: &AllowedModel,
    cache_dir: &Path,
    endpoint: Option<&str>,
) -> Result<(), String> {
    // Refuse before the log line and before any network use if the cache folder
    // is on a volume that isn't there any more.
    aft_db::root_cache::prepare_third_party_cache_dir(cache_dir)?;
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
                    .map_err(|error| format!("start model download runtime: {error}"))?
                    .block_on(download_missing(model, cache_dir, endpoint))
            })
            .map_err(|error| format!("start model download thread: {error}"))?
            .join()
            .map_err(|_| "model download thread panicked".to_string())?
    })
}

async fn download_missing(
    model: &AllowedModel,
    cache_dir: &Path,
    endpoint: &str,
) -> Result<(), String> {
    let client = Client::builder()
        .user_agent(concat!("aft/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(SILENCE_TIMEOUT)
        .proxy(aft_base::outbound_proxy::for_reqwest())
        .use_preconfigured_tls(crate::platform_tls::client_config()?)
        .build()
        .map_err(|error| format!("init model download: {error}"))?;
    let snapshot = pinned_snapshot_dir(cache_dir, model);
    let repo_dir = snapshot.ancestors().nth(2).unwrap_or(cache_dir);
    let blobs = repo_dir.join("blobs");
    for file in pinned_files(model) {
        let target = snapshot.join(file.path);
        create_dir(&blobs)?;
        create_dir(target.parent().unwrap_or(&snapshot))?;
        let url = format!(
            "{endpoint}/{}/resolve/{}/{}",
            model.repo, model.commit, file.path
        );
        download_file(&client, &url, &file, &blobs, &target)
            .await
            .map_err(|error| format!("failed to download {}: {error}", file.path))?;
    }
    Ok(())
}

/// Create a folder of the cache, but never the cache root itself: if its volume
/// vanished, that would put the model on the main disk.
fn create_dir(path: &Path) -> Result<(), String> {
    aft_db::root_cache::prepare_third_party_cache_dir(path)?;
    std::fs::create_dir_all(path).map_err(|error| format!("create {}: {error}", path.display()))
}

/// Download `file` to `target`, unless it's there. `target` only ever appears
/// with the pinned content.
async fn download_file(
    client: &Client,
    url: &str,
    file: &PinnedFile,
    blobs: &Path,
    target: &Path,
) -> Result<(), String> {
    let disk = |error: std::io::Error| format!("write to {}: {error}", blobs.display());
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(blobs.join(format!("{}.lock", file.sha256)))
        .map_err(disk)?;
    // Another process may be downloading the same file. It either finishes, and
    // the file is there, or it stops, and this download continues its part.
    lock.lock().map_err(disk)?;
    let _guard = AdvisoryLockGuard::from_locked_file(lock);
    if target.exists() {
        return Ok(());
    }

    let part_path = blobs.join(format!("{}.part", file.sha256));
    loop {
        let mut part = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part_path)
            .map_err(disk)?;
        let start = part.seek(SeekFrom::End(0)).map_err(disk)?;
        receive(client, url, &mut part, start).await?;
        drop(part);

        let actual = sha256_file(&part_path).map_err(disk)?;
        if actual == file.sha256 {
            return std::fs::rename(&part_path, target).map_err(disk);
        }
        std::fs::remove_file(&part_path).map_err(disk)?;
        // The part of an earlier download can be damaged, for example by a
        // crash, so that isn't the server's fault: start again from nothing.
        if start == 0 {
            return Err(format!("sha256 is {actual}, expected {}", file.sha256));
        }
        slog_info!("the part that was already there is damaged, starting again");
    }
}

/// Write the rest of the file to `part`, which already holds the first `start`
/// bytes. The caller checks the content.
async fn receive(client: &Client, url: &str, part: &mut File, start: u64) -> Result<(), String> {
    // Hugging Face redirects to addresses with a signature in them, which
    // doesn't belong in a log.
    let network = |error: reqwest::Error| render_error_source_chain(&error.without_url());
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
    if start > 0 && !continues_at(&response, start) {
        if response.status() == StatusCode::PARTIAL_CONTENT {
            return Err(format!(
                "the server sent another part than from byte {start}"
            ));
        }
        // The server ignored the range and sends the whole file.
        part.set_len(0)
            .and_then(|()| part.rewind())
            .map_err(|error| format!("clear the old part: {error}"))?;
    }
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        part.write_all(&chunk)
            .map_err(|error| format!("write the part: {error}"))?;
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

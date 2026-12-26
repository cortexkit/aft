use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_LENGTH, LOCATION, USER_AGENT};
use reqwest::{Client, Response, StatusCode, Url};
use tempfile::TempDir;
use tokio::time;

use crate::cache_paths::CachePaths;
use crate::digest::{sidecar_path, DigestCache};
use crate::extract;
use crate::http::{self, bounded, check_cancel, http_error};
use crate::lock::{remove_if_present, InstallLock};
use crate::tables::{ArchiveType, GithubSpec, Host, InstallSource, Layout, ServerSpec};
use crate::validate::{
    has_required_runtime, smoke_github_binary, GithubFailureMarker, GithubMetadata, SmokeVerdict,
    ValidatedInstall,
};
use crate::version::{
    pick_github_release, strip_tag_v, tag_candidates, validate_pin, GithubAsset, GithubRelease,
    VersionCheck,
};

const API: &str = "https://api.github.com";
const ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
    "codeload.github.com",
];
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const TAG_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_START: Duration = Duration::from_secs(120);
// An archive is up to 120 MB and a retry starts from zero, so a slow download
// may go on for as long as data arrives. The total ends one that never would.
const DOWNLOAD_STALL: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_REDIRECTS: usize = 5;
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct GithubInstaller {
    client: Client,
    authorization: Option<HeaderValue>,
}

pub struct GithubInstallOptions<'a> {
    pub host: Host,
    pub pin: Option<&'a str>,
    pub grace_days: u64,
    pub now: &'a (dyn Fn() -> DateTime<Utc> + Sync),
}

#[derive(Debug)]
pub enum GithubOutcome {
    Installed {
        install: ValidatedInstall,
        recheck_at: Option<DateTime<Utc>>,
    },
    Current {
        recheck_at: Option<DateTime<Utc>>,
    },
    Kept {
        recheck_at: DateTime<Utc>,
    },
    Backoff {
        retry_at: DateTime<Utc>,
        reason: String,
    },
    Failed {
        retry_at: Option<DateTime<Utc>>,
        reason: String,
    },
    Skipped {
        reason: String,
    },
    Busy,
}

impl GithubInstaller {
    /// The client must come from `http::client_builder`, with automatic
    /// redirects off and no default Authorization header.
    pub fn new(client: Client, token: Option<String>) -> io::Result<Self> {
        let authorization = token
            .filter(|token| !token.is_empty())
            .map(|token| {
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| invalid("invalid GitHub token header"))?;
                value.set_sensitive(true);
                Ok::<_, io::Error>(value)
            })
            .transpose()?;
        Ok(Self {
            client,
            authorization,
        })
    }

    pub fn from_environment() -> io::Result<Self> {
        Self::new(http::platform_client()?, std::env::var("GITHUB_TOKEN").ok())
    }

    async fn get(&self, mut url: Url, api: bool) -> io::Result<Response> {
        let mut authorization = api.then_some(self.authorization.as_ref()).flatten();
        for hop in 0..=MAX_REDIRECTS {
            check_url(&url)?;
            if url.host_str() != Some("api.github.com") || url.port_or_known_default() != Some(443)
            {
                authorization = None;
            }
            let mut request = self
                .client
                .get(url.clone())
                .header(USER_AGENT, http::USER_AGENT);
            if api {
                request = request
                    .header(ACCEPT, "application/vnd.github+json")
                    .header("x-github-api-version", "2022-11-28");
            }
            if let Some(value) = authorization {
                request = request.header(AUTHORIZATION, value);
            }
            let response = request.send().await.map_err(http_error)?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            if hop == MAX_REDIRECTS {
                return Err(invalid("too many GitHub redirects (limit 5)"));
            }
            let next = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .ok_or_else(|| invalid("GitHub redirect lacks a valid Location"))?;
            url = url.join(next).map_err(invalid)?;
        }
        unreachable!("redirect loop returns at the last hop")
    }

    async fn release_list(
        &self,
        repo: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Vec<GithubRelease>> {
        let url =
            Url::parse(&format!("{API}/repos/{repo}/releases?per_page=30")).map_err(invalid)?;
        bounded(LIST_TIMEOUT, cancelled, async {
            successful(self.get(url, true).await?)?
                .json()
                .await
                .map_err(http_error)
        })
        .await
    }

    async fn release_by_tag(
        &self,
        repo: &str,
        tag: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Option<GithubRelease>> {
        let tags = tag_candidates(tag).map_err(invalid)?;
        bounded(TAG_TIMEOUT, cancelled, async {
            let mut error = None;
            for candidate in tags {
                check_cancel(cancelled)?;
                let url = Url::parse(&format!("{API}/repos/{repo}/releases/tags/{candidate}"))
                    .map_err(invalid)?;
                let response = match self.get(url, true).await {
                    Ok(response) => response,
                    Err(cause) => {
                        error = Some(cause);
                        continue;
                    }
                };
                if response.status() == StatusCode::NOT_FOUND {
                    continue;
                }
                let response = successful(response)?;
                let release: GithubRelease = response.json().await.map_err(http_error)?;
                strip_tag_v(&release.tag).ok_or_else(|| invalid("unsafe GitHub release tag"))?;
                return Ok(Some(release));
            }
            error.map_or(Ok(None), Err)
        })
        .await
    }

    async fn download(
        &self,
        asset: &GithubAsset,
        path: PathBuf,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Downloaded> {
        if asset.size.is_some_and(|size| size > MAX_DOWNLOAD_BYTES) {
            return Err(invalid("declared GitHub asset exceeds 256 MiB"));
        }
        let url = Url::parse(&asset.url).map_err(invalid)?;
        bounded(DOWNLOAD_TIMEOUT, cancelled, async {
            // Redirects and headers share the first byte's deadline.
            let start_deadline = time::Instant::now() + DOWNLOAD_START;
            let mut response =
                successful(advancing(start_deadline, DOWNLOAD_START, self.get(url, false)).await?)?;
            let content_length = response.headers().get(CONTENT_LENGTH);
            if content_length
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|size| size > MAX_DOWNLOAD_BYTES)
            {
                return Err(invalid("GitHub Content-Length exceeds 256 MiB"));
            }
            check_cancel(cancelled)?;
            fs::create_dir_all(path.parent().expect("archive has a package directory"))?;
            // The repo lock excludes live writers, so an archive left by a
            // crash can be removed. Leave symlinks for create_new to reject.
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                remove_if_present(&path)?;
            }
            let handle = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            let archive = Downloaded(path);
            // Do not leave a detached filesystem write holding the partial
            // file open when a timeout or cancellation drops this future.
            let mut file = handle;
            let mut received = 0;
            loop {
                let (deadline, limit) = if received == 0 {
                    (start_deadline, DOWNLOAD_START)
                } else {
                    (time::Instant::now() + DOWNLOAD_STALL, DOWNLOAD_STALL)
                };
                let Some(bytes) = advancing(deadline, limit, async {
                    loop {
                        let chunk = response.chunk().await.map_err(http_error)?;
                        if chunk.as_ref().is_none_or(|bytes| !bytes.is_empty()) {
                            return Ok(chunk);
                        }
                    }
                })
                .await?
                else {
                    break;
                };
                received += bytes.len() as u64;
                if received > MAX_DOWNLOAD_BYTES {
                    return Err(invalid("streamed GitHub asset exceeds 256 MiB"));
                }
                for block in bytes.chunks(128 * 1024) {
                    check_cancel(cancelled)?;
                    file.write_all(block)?;
                }
                // A download with buffered data must still yield to its deadline.
                tokio::task::consume_budget().await;
            }
            Ok(archive)
        })
        .await
    }

    /// Attempt one installation. The coordinator handles waiting for a busy
    /// cache and revalidates the final cache against current settings.
    /// `before_install` runs while holding the repo lock, immediately before
    /// changing the payload. It must only withdraw the published folder: no
    /// I/O and no call back into the installer.
    pub async fn install(
        &self,
        paths: &CachePaths,
        spec: &ServerSpec,
        options: GithubInstallOptions<'_>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
        before_install: impl FnOnce() + Send + 'static,
    ) -> io::Result<GithubOutcome> {
        let InstallSource::Github(github) = spec.source else {
            return Err(invalid("server is not installed from GitHub"));
        };
        if !github.supports(Some(options.host)) {
            return Ok(GithubOutcome::Skipped {
                reason: "unsupported platform for GitHub asset".into(),
            });
        }
        check_cancel(&cancelled)?;
        let pin = validate_pin(options.pin).map_err(invalid)?;
        let Some(lock) = InstallLock::try_acquire(paths, github.repo, (options.now)())? else {
            return Ok(GithubOutcome::Busy);
        };
        let lock = Arc::new(lock);
        let stop_on_drop = CancelOnDrop::default();
        let flag = Arc::clone(&stop_on_drop.0);
        let cancelled = move || cancelled() || flag.load(Ordering::Relaxed);
        let pkg = paths.github(spec.id);
        if let Some(marker) = GithubFailureMarker::read(&pkg) {
            if let Some(retry_at) = marker.retry_at((options.now)(), pin) {
                return Ok(GithubOutcome::Backoff {
                    retry_at,
                    reason: marker.error,
                });
            }
            check_cancel(&cancelled)?;
            GithubFailureMarker::clear(&pkg)?;
        }

        let (target, recheck_at, blocked) = self
            .resolve_target(
                &paths.version_check(github.repo),
                github.repo,
                pin,
                &options,
                &cancelled,
            )
            .await?;
        check_cancel(&cancelled)?;
        let previous = GithubMetadata::read(&pkg);
        if let Some(meta) = previous.as_ref().filter(|meta| {
            target
                .as_ref()
                .is_none_or(|release| release.tag == meta.installed.version)
        }) {
            let binary = paths.github_binary(
                spec.id,
                spec.binary,
                github,
                options.host.platform,
                Some(&meta.installed.version),
            );
            if certified_current(
                github,
                meta,
                binary,
                paths.github_extracted(spec.id),
                Arc::clone(&lock),
                cancelled.clone(),
            )
            .await?
            {
                return Ok(match (target.is_some(), recheck_at) {
                    (false, Some(recheck_at)) => GithubOutcome::Kept { recheck_at },
                    _ => GithubOutcome::Current { recheck_at },
                });
            }
        }
        let Some(release) = target else {
            let reason = if blocked {
                format!(
                    "all releases are within the {}-day grace window",
                    options.grace_days
                )
            } else {
                "no eligible GitHub release".into()
            };
            return Ok(GithubOutcome::Skipped { reason });
        };

        let mut archive_sha = String::new();
        let result = self
            .install_release(
                InstallRelease {
                    pkg: &pkg,
                    tag: &release.tag,
                    assets: &release.assets,
                    previous: previous.as_ref(),
                    spec,
                    github,
                    host: options.host,
                    lock: Arc::clone(&lock),
                },
                &mut archive_sha,
                options.now,
                cancelled.clone(),
                before_install,
            )
            .await;

        match result {
            Ok(install) => Ok(GithubOutcome::Installed {
                install,
                recheck_at,
            }),
            Err(error) => {
                check_cancel(&cancelled)?;
                if error.kind() == io::ErrorKind::Interrupted {
                    return Err(error);
                }
                let reason = error.to_string();
                let now = (options.now)();
                let marker = GithubFailureMarker::new(now, &release.tag, &archive_sha, &reason);
                let retry_at = match marker.write(&pkg) {
                    Ok(()) => marker.retry_at(now, pin),
                    Err(cause) => {
                        tracing::warn!(
                            server = %spec.id, code = ?cause.kind(), error = %cause,
                            "LSP installer could not write the GitHub failure marker"
                        );
                        None
                    }
                };
                Ok(GithubOutcome::Failed { retry_at, reason })
            }
        }
    }

    async fn resolve_target(
        &self,
        check_path: &Path,
        repo: &str,
        pin: Option<&str>,
        options: &GithubInstallOptions<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<(Option<GithubRelease>, Option<DateTime<Utc>>, bool)> {
        if let Some(pin) = pin {
            let release = self
                .release_by_tag(repo, pin, cancelled)
                .await?
                .ok_or_else(|| invalid(format!("pinned tag {pin} not found on GitHub")))?;
            return Ok((Some(release), None, false));
        }

        let now = (options.now)();
        if let Some(check) = VersionCheck::read(check_path) {
            if let Some(tag) = check.github_cached_tag(now, options.grace_days) {
                match self.release_by_tag(repo, tag, cancelled).await {
                    Ok(Some(release)) => {
                        return Ok((
                            Some(release),
                            Some(check.recheck_at(now, options.grace_days)),
                            false,
                        ))
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
                    _ => {}
                }
            }
        }
        let mut releases = self.release_list(repo, cancelled).await?;
        check_cancel(cancelled)?;
        let now = (options.now)();
        let pick = pick_github_release(&releases, now, options.grace_days).map_err(invalid)?;
        let blocked = pick.blocked_by_grace;
        let index = pick.release.and_then(|selected| {
            releases
                .iter()
                .position(|release| std::ptr::eq(release, selected))
        });
        let target = index.map(|index| releases.swap_remove(index));
        if let Some(release) = &target {
            strip_tag_v(&release.tag).ok_or_else(|| invalid("unsafe GitHub release tag"))?;
        }
        let check = VersionCheck::github(
            now,
            target.as_ref().map(|release| release.tag.as_str()),
            options.grace_days,
        );
        check.write(check_path)?;
        Ok((
            target,
            Some(check.recheck_at(now, options.grace_days)),
            blocked,
        ))
    }

    async fn install_release(
        &self,
        release: InstallRelease<'_>,
        archive_sha: &mut String,
        now: &(dyn Fn() -> DateTime<Utc> + Sync),
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
        before_install: impl FnOnce() + Send + 'static,
    ) -> io::Result<ValidatedInstall> {
        let version =
            strip_tag_v(release.tag).ok_or_else(|| invalid("unsafe GitHub release tag"))?;
        let rule = release
            .github
            .asset(release.host, version)
            .ok_or_else(|| invalid("no GitHub asset for host"))?;
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == rule.name)
            .ok_or_else(|| {
                invalid(format!(
                    "asset {} not found in release {}",
                    rule.name, release.tag
                ))
            })?;
        let archive = self
            .download(asset, release.pkg.join(rule.name), &cancelled)
            .await?;
        let job = Prepare {
            archive,
            kind: rule.archive,
            tag: release.tag.to_owned(),
            expected_sha: release
                .previous
                .and_then(|meta| meta.archive_digest_for(release.tag))
                .map(str::to_owned),
            relative_binary: release.github.binary_in_archive(
                release.host.platform,
                release.spec.binary,
                version,
            ),
            github: release.github,
            lock: release.lock,
        };
        let prepare_cancel = cancelled.clone();
        let (sha, staged) = worker(move || Ok(job.prepare(&prepare_cancel))).await?;
        *archive_sha = sha;
        check_cancel(&cancelled)?;
        let staged = staged?;
        let binary = staged
            .root
            .path()
            .join("extracted")
            .join(&staged.relative_binary);
        let Some(verdict) = smoke_github_binary(release.github, &binary, &cancelled).await? else {
            return Err(invalid("staged binary failed runtime smoke check"));
        };
        let pkg = release.pkg.to_owned();
        let tag = release.tag.to_owned();
        let layout = release.github.layout;
        let archive_sha = archive_sha.clone();
        let binary_name = release.host.platform.executable_name(release.spec.binary);
        let transaction = Commit {
            staged,
            pkg,
            tag,
            layout,
            archive_sha,
            verdict,
            binary_name,
            now: now(),
        };
        worker(move || transaction.commit(&cancelled, before_install)).await
    }
}

struct InstallRelease<'a> {
    pkg: &'a Path,
    tag: &'a str,
    assets: &'a [GithubAsset],
    previous: Option<&'a GithubMetadata>,
    spec: &'a ServerSpec,
    github: GithubSpec,
    host: Host,
    lock: Arc<InstallLock>,
}

#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct Downloaded(PathBuf);

impl Drop for Downloaded {
    fn drop(&mut self) {
        for path in [&self.0, &sidecar_path(&self.0)] {
            if let Err(error) = fs::remove_file(path) {
                if error.kind() != io::ErrorKind::NotFound {
                    log::warn!(
                        "LSP installer: could not remove download {}: {error}",
                        path.display()
                    );
                }
            }
        }
    }
}

async fn worker<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(io::Error::other)?
}

/// Cache validation normally runs before scheduling the install. Only skip a
/// download for a still-certified cache; do not quarantine or migrate while
/// probing: a replacement archive for the same tag still needs to match the
/// digest recorded for the previous install.
async fn certified_current(
    github: GithubSpec,
    meta: &GithubMetadata,
    binary: PathBuf,
    extracted: PathBuf,
    lock: Arc<InstallLock>,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> io::Result<bool> {
    let Some(sha) = meta
        .binary_sha256
        .as_ref()
        .filter(|sha| {
            meta.layout == Some(github.layout)
                && meta.installed.sha256.as_ref() == Some(sha)
                && meta
                    .smoke
                    .as_ref()
                    .is_some_and(|smoke| smoke.binary_sha256 == **sha)
        })
        .cloned()
    else {
        return Ok(false);
    };
    let version = meta.installed.version.clone();
    worker(move || {
        let _lock = lock;
        if !has_required_runtime(github, &extracted, &version) {
            return Ok(false);
        }
        match DigestCache::default().sha256_with_cancel(&binary, cancelled) {
            Ok(actual) => Ok(actual == sha),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(_) => Ok(false),
        }
    })
    .await
}

struct Prepare {
    archive: Downloaded,
    kind: ArchiveType,
    tag: String,
    expected_sha: Option<String>,
    relative_binary: PathBuf,
    github: GithubSpec,
    lock: Arc<InstallLock>,
}

struct Staged {
    // Drop the temporary directory before the lock pin, including if the
    // caller drops the installation future while the blocking task runs.
    root: TempDir,
    relative_binary: PathBuf,
    _lock: Arc<InstallLock>,
}

impl Prepare {
    fn prepare(self, cancelled: &dyn Fn() -> bool) -> (String, io::Result<Staged>) {
        let mut sha = String::new();
        let result = (|| {
            sha = DigestCache::default().sha256_with_cancel(&self.archive.0, cancelled)?;
            if self
                .expected_sha
                .as_ref()
                .is_some_and(|expected| expected != &sha)
            {
                return Err(invalid(
                    "GitHub archive digest changed for the recorded tag",
                ));
            }
            let pkg = self
                .archive
                .0
                .parent()
                .expect("archive has a package directory");
            let root = tempfile::Builder::new()
                .prefix(".staging-")
                .tempdir_in(pkg)?;
            let extracted = root.path().join("extracted");
            fs::create_dir(&extracted)?;
            extract::extract(&self.archive.0, self.kind, &extracted, cancelled)?;
            extract::unwrap_single_folder(&extracted, &self.relative_binary)?;
            let binary = extracted.join(&self.relative_binary);
            if !fs::symlink_metadata(&binary).is_ok_and(|meta| meta.file_type().is_file()) {
                return Err(invalid("staged archive lacks its executable"));
            }
            if !has_required_runtime(self.github, &extracted, &self.tag) {
                return Err(invalid(
                    "missing required runtime files in staged distribution",
                ));
            }
            executable(&binary)?;
            Ok(Staged {
                root,
                relative_binary: self.relative_binary,
                _lock: Arc::clone(&self.lock),
            })
        })();
        drop(self.archive);
        (sha, result)
    }
}

fn executable(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

struct Commit {
    staged: Staged,
    pkg: PathBuf,
    tag: String,
    layout: Layout,
    archive_sha: String,
    verdict: SmokeVerdict,
    binary_name: String,
    now: DateTime<Utc>,
}

impl Commit {
    fn commit(
        self,
        cancelled: &dyn Fn() -> bool,
        before_install: impl FnOnce(),
    ) -> io::Result<ValidatedInstall> {
        let stage = self.staged.root.path();
        let staged_binary = stage.join("extracted").join(&self.staged.relative_binary);
        let digests = DigestCache::default();
        // A release can contain arbitrary sibling files, including its own
        // digest sidecar. Only use a sidecar the installer generated.
        remove_if_present(&sidecar_path(&staged_binary))?;
        let sha = digests.sha256_with_cancel(&staged_binary, cancelled)?;
        let standalone = self.layout == Layout::Standalone;
        let installed_binary = if standalone {
            let bin = stage.join("bin");
            fs::create_dir(&bin)?;
            let copy = bin.join(&self.binary_name);
            extract::copy_staged_file(&staged_binary, &copy, cancelled)?;
            executable(&copy)?;
            self.pkg.join("bin").join(&self.binary_name)
        } else {
            self.pkg
                .join("extracted")
                .join(&self.staged.relative_binary)
        };
        let mut swap = Swap::new(&self.pkg)?;
        check_cancel(cancelled)?;
        before_install();
        swap.place(stage, "extracted")?;
        if standalone {
            swap.place(stage, "bin")?;
        }
        // A rename or copy may change the file identity. Stamp the final
        // executable with its actual identity and verify it against staging.
        if digests.sha256_with_cancel(&installed_binary, cancelled)? != sha {
            return Err(invalid("installed executable changed during the swap"));
        }
        check_cancel(cancelled)?;
        GithubMetadata::certified(
            self.now,
            self.tag.clone(),
            sha.clone(),
            Some(self.archive_sha),
            self.layout,
            self.verdict,
        )
        .write(&self.pkg)?;
        swap.committed = true;
        Ok(ValidatedInstall {
            folder: installed_binary
                .parent()
                .expect("binary has an install directory")
                .to_owned(),
            version: self.tag,
            sha256: sha,
        })
    }
}

struct Swap<'a> {
    pkg: &'a Path,
    saved: Option<TempDir>,
    changes: Vec<Change>,
    committed: bool,
}

struct Change {
    name: &'static str,
    backup: bool,
    installed: bool,
}

impl<'a> Swap<'a> {
    fn new(pkg: &'a Path) -> io::Result<Self> {
        let saved = tempfile::Builder::new()
            .prefix(".rollback-")
            .tempdir_in(pkg)?;
        Ok(Self {
            pkg,
            saved: Some(saved),
            changes: Vec::new(),
            committed: false,
        })
    }

    fn place(&mut self, stage: &Path, name: &'static str) -> io::Result<()> {
        let dest = self.pkg.join(name);
        let backup = self
            .saved
            .as_ref()
            .expect("live rollback directory")
            .path()
            .join(name);
        let saved = match fs::rename(&dest, backup) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        self.changes.push(Change {
            name,
            backup: saved,
            installed: false,
        });
        fs::rename(stage.join(name), dest)?;
        self.changes.last_mut().expect("new change").installed = true;
        Ok(())
    }
}

impl Drop for Swap<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(saved) = self.saved.take() else {
            return;
        };
        let mut restore_failed = false;
        for change in self.changes.iter().rev() {
            let destination = self.pkg.join(change.name);
            let backup = saved.path().join(change.name);
            let result = (|| {
                if change.installed {
                    fs::remove_dir_all(&destination)?;
                }
                if change.backup {
                    fs::rename(backup, &destination)?;
                }
                Ok::<_, io::Error>(())
            })();
            if let Err(error) = result {
                tracing::error!(
                    path = %destination.display(), code = ?error.kind(), error = %error,
                    "LSP installer could not roll back a server installation"
                );
                restore_failed = true;
            }
        }
        if restore_failed {
            let path = saved.keep();
            tracing::error!(
                path = %path.display(), reason = "rollback_failed",
                "LSP installer preserved the prior GitHub payload after rollback failed"
            );
        }
    }
}

fn check_url(url: &Url) -> io::Result<()> {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            "GitHub requests require HTTPS without URL credentials",
        ));
    }
    if !url
        .host_str()
        .is_some_and(|host| ALLOWED_HOSTS.contains(&host))
    {
        return Err(invalid("URL host is not in the GitHub allowlist"));
    }
    Ok(())
}

/// One wait for the download server. The caller's limit covers all of them.
async fn advancing<T>(
    deadline: time::Instant,
    limit: Duration,
    step: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    time::timeout_at(deadline, step).await.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("download received no data for {} s", limit.as_secs()),
        ))
    })
}

fn successful(response: Response) -> io::Result<Response> {
    response.error_for_status().map_err(http_error)
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

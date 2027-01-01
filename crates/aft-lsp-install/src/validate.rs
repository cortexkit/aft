use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize, Serializer};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{self, Instant};

use crate::cache_paths::{CachePaths, FAILED_FILE, INSTALLED_FILE};
use crate::digest::DigestCache;
use crate::lock::{iso_time, remove_if_present, InstallLock};
use crate::quarantine;
use crate::tables::{GithubSpec, Host, InstallSource, Layout, Platform, RuntimeKind, ServerSpec};
use crate::version::{is_safe_version, strip_tag_v};

pub const LOCK_TIMEOUT_REASON: &str = "install lock held by another process for 20 minutes";
// Longer than the 15 minutes that the process with the lock may download for.
const LOCK_WAIT: Duration = Duration::from_secs(20 * 60);
const LOCK_POLL: Duration = Duration::from_secs(1);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(2);
const SMOKE_OUTPUT_LIMIT: usize = 64 * 1024;
const FAILURE_BACKOFF_MS: i64 = 6 * 60 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedInstall {
    pub folder: PathBuf,
    pub version: String,
    pub sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CacheStatus {
    Hit(ValidatedInstall),
    Miss,
    Busy,
    LockTimeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NpmMetadata {
    pub version: String,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub installed_at: String,
    #[serde(
        default,
        deserialize_with = "nonempty_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub sha256: Option<String>,
}

impl NpmMetadata {
    pub fn read(install_dir: &Path) -> Option<Self> {
        read_json(&install_dir.join(INSTALLED_FILE))
    }

    pub fn write(&self, install_dir: &Path) -> io::Result<()> {
        write_json(&install_dir.join(INSTALLED_FILE), self)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SmokeVerdict {
    Passed,
    Timeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmokeRecord {
    pub binary_sha256: String,
    pub verdict: SmokeVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubMetadata {
    #[serde(flatten)]
    pub installed: NpmMetadata,
    #[serde(
        default,
        deserialize_with = "nonempty_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub binary_sha256: Option<String>,
    #[serde(
        default,
        deserialize_with = "nonempty_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub archive_sha256: Option<String>,
    #[serde(
        default,
        deserialize_with = "read_layout",
        serialize_with = "write_layout",
        skip_serializing_if = "Option::is_none"
    )]
    pub layout: Option<Layout>,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub smoke: Option<SmokeRecord>,
}

impl GithubMetadata {
    pub fn certified(
        now: DateTime<Utc>,
        version: String,
        sha256: String,
        archive_sha256: Option<String>,
        layout: Layout,
        verdict: SmokeVerdict,
    ) -> Self {
        Self {
            installed: NpmMetadata {
                version,
                installed_at: iso_time(now),
                sha256: Some(sha256.clone()),
            },
            binary_sha256: Some(sha256.clone()),
            archive_sha256,
            layout: Some(layout),
            smoke: Some(SmokeRecord {
                binary_sha256: sha256,
                verdict,
            }),
        }
    }

    pub fn read(install_dir: &Path) -> Option<Self> {
        read_json(&install_dir.join(INSTALLED_FILE))
    }

    pub fn write(&self, install_dir: &Path) -> io::Result<()> {
        write_json(&install_dir.join(INSTALLED_FILE), self)
    }

    /// Archive digests are only comparable for the exact tag recorded on disk.
    pub fn archive_digest_for(&self, tag: &str) -> Option<&str> {
        (self.installed.version == tag)
            .then(|| {
                self.archive_sha256
                    .as_deref()
                    .or_else(|| self.legacy_archive_digest())
            })
            .flatten()
    }

    fn legacy_archive_digest(&self) -> Option<&str> {
        if self.binary_sha256.is_none() && self.archive_sha256.is_none() {
            self.installed.sha256.as_deref()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubFailureMarker {
    pub release: String,
    pub sha256: String,
    pub error: String,
    pub at: String,
}

impl GithubFailureMarker {
    pub fn new(now: DateTime<Utc>, release: &str, sha256: &str, error: &str) -> Self {
        Self {
            release: release.to_owned(),
            sha256: sha256.to_owned(),
            error: error.split_whitespace().collect::<Vec<_>>().join(" "),
            at: iso_time(now),
        }
    }

    pub fn read(install_dir: &Path) -> Option<Self> {
        let marker: Self = read_json(&install_dir.join(FAILED_FILE))?;
        DateTime::parse_from_rfc3339(&marker.at).ok()?;
        Some(marker)
    }

    /// Call under the repo lock, including when a failed install has no payload yet.
    pub fn write(&self, install_dir: &Path) -> io::Result<()> {
        fs::create_dir_all(install_dir)?;
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        atomic_write(
            &install_dir.join(FAILED_FILE),
            &bytes,
            AtomicWriteDurability::None,
        )
    }

    pub fn clear(install_dir: &Path) -> io::Result<()> {
        remove_if_present(&install_dir.join(FAILED_FILE))
    }

    pub fn retry_at(&self, now: DateTime<Utc>, pin: Option<&str>) -> Option<DateTime<Utc>> {
        let at = DateTime::parse_from_rfc3339(&self.at).ok()?.to_utc();
        let release = |tag: &str| {
            tag.strip_prefix('v').unwrap_or(tag)
                == self.release.strip_prefix('v').unwrap_or(&self.release)
        };
        let fresh =
            now.timestamp_millis().abs_diff(at.timestamp_millis()) < FAILURE_BACKOFF_MS as u64;
        if fresh && pin.filter(|pin| !pin.is_empty()).is_none_or(release) {
            at.checked_add_signed(TimeDelta::milliseconds(FAILURE_BACKOFF_MS))
        } else {
            None
        }
    }

    pub fn blocks_retry(&self, now: DateTime<Utc>, pin: Option<&str>) -> bool {
        self.retry_at(now, pin).is_some()
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    if !path.is_file() {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    atomic_write(
        path,
        &serde_json::to_vec(value)?,
        AtomicWriteDurability::None,
    )
}

fn optional_value<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    de: D,
) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(de)?).ok())
}

fn nonempty_string<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    Ok(optional_value::<_, String>(de)?.filter(|value| !value.is_empty()))
}

fn string_or_empty<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    Ok(optional_value(de)?.unwrap_or_default())
}

fn read_layout<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Layout>, D::Error> {
    Ok(match optional_value::<_, String>(de)?.as_deref() {
        Some("distribution") => Some(Layout::Distribution),
        Some("standalone") => Some(Layout::Standalone),
        _ => None,
    })
}

fn write_layout<S: Serializer>(layout: &Option<Layout>, ser: S) -> Result<S::Ok, S::Error> {
    match layout {
        Some(Layout::Distribution) => ser.serialize_str("distribution"),
        Some(Layout::Standalone) => ser.serialize_str("standalone"),
        None => ser.serialize_none(),
    }
}

pub struct CacheValidator {
    paths: CachePaths,
    digests: Arc<DigestCache>,
    smoke_timeout: Duration,
}

impl CacheValidator {
    pub fn new(paths: CachePaths) -> Self {
        Self {
            paths,
            digests: Arc::new(DigestCache::default()),
            smoke_timeout: SMOKE_TIMEOUT,
        }
    }

    pub fn paths(&self) -> &CachePaths {
        &self.paths
    }

    pub fn digests(&self) -> &DigestCache {
        &self.digests
    }

    /// Validate immediately if the lock is free; never wait for a peer here.
    pub async fn validate(
        &self,
        spec: &ServerSpec,
        host: Host,
        pin: Option<&str>,
        now: DateTime<Utc>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> io::Result<CacheStatus> {
        check_cancel(&cancelled)?;
        let paths = self.paths();
        let lock = match spec.source {
            InstallSource::Npm(npm) => {
                if !paths.package(npm.package).try_exists()? {
                    return Ok(CacheStatus::Miss);
                }
                InstallLock::try_acquire_existing(paths, npm.package, now)?
            }
            InstallSource::Github(github) => {
                if !paths.github(spec.id).try_exists()? {
                    return Ok(if InstallLock::is_busy(paths, github.repo, now)? {
                        CacheStatus::Busy
                    } else {
                        CacheStatus::Miss
                    });
                }
                InstallLock::try_acquire(paths, github.repo, now)?
            }
        };
        let Some(lock) = lock else {
            return Ok(CacheStatus::Busy);
        };
        match spec.source {
            InstallSource::Npm(_) => {
                self.validate_npm_under_lock(&lock, spec, host, pin, now, cancelled)
                    .await
            }
            InstallSource::Github(_) => {
                self.validate_github_under_lock(&lock, spec, host, now, cancelled)
                    .await
            }
        }
    }

    /// Revalidate while a peer owns the cache. Dropping this future cancels
    /// the sleep; it does not spawn a waiter that outlives the caller.
    pub async fn wait_for_cache(
        &self,
        spec: &ServerSpec,
        host: Host,
        pin: Option<&str>,
        now: impl Fn() -> DateTime<Utc>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> io::Result<CacheStatus> {
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            check_cancel(&cancelled)?;
            if Instant::now() >= deadline {
                return Ok(CacheStatus::LockTimeout);
            }
            let status = self
                .validate(spec, host, pin, now(), cancelled.clone())
                .await?;
            if status != CacheStatus::Busy {
                return Ok(status);
            }
            time::sleep_until((Instant::now() + LOCK_POLL).min(deadline)).await;
        }
    }

    /// Writers can use the same gate without reacquiring their own lock.
    pub async fn validate_npm_under_lock(
        &self,
        lock: &InstallLock,
        spec: &ServerSpec,
        host: Host,
        pin: Option<&str>,
        now: DateTime<Utc>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> io::Result<CacheStatus> {
        let InstallSource::Npm(npm) = spec.source else {
            return Err(wrong_source());
        };
        let paths = self.paths();
        quarantine::require_lock(lock, paths, npm.package)?;
        check_cancel(&cancelled)?;
        let folder = paths.npm_bin(npm.package);
        let binary = installed_binary(&folder, spec.binary, host.platform);
        let install_dir = paths.package(npm.package);
        if binary.is_none() && !has_metadata_entry(&install_dir)? {
            return Ok(CacheStatus::Miss);
        }
        let reject = |reason: &str| {
            check_cancel(&cancelled)?;
            quarantine::npm(lock, paths, npm.package, now, reason)?;
            Ok(CacheStatus::Miss)
        };
        let Some((meta, binary)) = NpmMetadata::read(&install_dir).zip(binary) else {
            return reject("missing/unsafe metadata or binary");
        };
        let Some(recorded) = meta
            .sha256
            .as_deref()
            .filter(|_| is_safe_version(&meta.version))
        else {
            return reject("missing/unsafe metadata or binary");
        };
        let sha256 = match self.hash(lock, binary, cancelled.clone()).await {
            Ok(hash) if hash == recorded => hash,
            Ok(hash) => return reject(&format!("recorded {recorded}, current {hash}")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => return reject(&format!("could not hash binary: {error}")),
        };
        check_cancel(&cancelled)?;
        if !npm.installed_version_allowed(&meta.version, pin) {
            return Ok(CacheStatus::Miss);
        }
        Ok(CacheStatus::Hit(ValidatedInstall {
            folder,
            version: meta.version,
            sha256,
        }))
    }

    /// Validate or migrate the cached GitHub metadata without a download.
    pub async fn validate_github_under_lock(
        &self,
        lock: &InstallLock,
        spec: &ServerSpec,
        host: Host,
        now: DateTime<Utc>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
    ) -> io::Result<CacheStatus> {
        let InstallSource::Github(github) = spec.source else {
            return Err(wrong_source());
        };
        let paths = self.paths();
        quarantine::require_lock(lock, paths, github.repo)?;
        check_cancel(&cancelled)?;
        let install_dir = paths.github(spec.id);
        let meta = GithubMetadata::read(&install_dir);
        let distribution_tag = meta
            .as_ref()
            .filter(|meta| meta.layout == Some(Layout::Distribution))
            .map(|meta| meta.installed.version.as_str());
        let nominal = paths.github_binary(
            spec.id,
            spec.binary,
            github,
            host.platform,
            distribution_tag,
        );
        let folder = nominal
            .parent()
            .expect("cached binary has a parent")
            .to_owned();
        let binary = installed_binary(&folder, spec.binary, host.platform);
        if binary.is_none() && !has_metadata_entry(&install_dir)? {
            return Ok(CacheStatus::Miss);
        }
        let reject = |reason: &str| {
            check_cancel(&cancelled)?;
            quarantine::github(lock, paths, github.repo, spec.id, now, reason)?;
            Ok(CacheStatus::Miss)
        };
        let Some((meta, binary)) = meta
            .zip(binary)
            .filter(|(meta, _)| is_safe_version(&meta.installed.version))
        else {
            return reject("missing/unsafe metadata or binary");
        };
        if github.layout == Layout::Distribution && meta.layout != Some(Layout::Distribution) {
            return reject("distribution was installed without its runtime layout");
        }
        let Some(recorded) = meta
            .binary_sha256
            .as_deref()
            .or(meta.installed.sha256.as_deref())
        else {
            return reject("missing recorded digest");
        };
        let sha256 = match self.hash(lock, binary.clone(), cancelled.clone()).await {
            Ok(hash) if meta.legacy_archive_digest().is_some() || hash == recorded => hash,
            Ok(hash) => return reject(&format!("recorded {recorded}, current {hash}")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => return reject(&format!("could not hash binary: {error}")),
        };
        let version = &meta.installed.version;
        check_cancel(&cancelled)?;
        if !has_required_runtime(github, &paths.github_extracted(spec.id), version) {
            return reject("missing required runtime files");
        }
        let certified = meta.layout == Some(github.layout)
            && meta.installed.sha256.as_deref() == Some(&sha256)
            && meta.binary_sha256.as_deref() == Some(&sha256)
            && meta
                .smoke
                .as_ref()
                .is_some_and(|smoke| smoke.binary_sha256 == sha256);
        if !certified {
            let Some(verdict) =
                smoke_github_binary_with_timeout(github, &binary, &cancelled, self.smoke_timeout)
                    .await?
            else {
                return reject("cached binary failed runtime smoke check");
            };
            match self.hash(lock, binary, cancelled.clone()).await {
                Ok(hash) if hash == sha256 => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
                _ => return Ok(CacheStatus::Miss), // Do not certify a binary that changed during smoke.
            }
            check_cancel(&cancelled)?;
            let archive = meta.archive_digest_for(version).map(str::to_owned);
            let certified = GithubMetadata::certified(
                now,
                version.clone(),
                sha256.clone(),
                archive,
                github.layout,
                verdict,
            );
            if let Err(error) = certified.write(&install_dir) {
                tracing::warn!(
                    path = %install_dir.display(), code = ?error.kind(), error = %error,
                    "LSP installer could not rewrite the installed server metadata"
                );
            }
        }
        Ok(CacheStatus::Hit(ValidatedInstall {
            folder,
            version: meta.installed.version,
            sha256,
        }))
    }

    async fn hash(
        &self,
        lock: &InstallLock,
        path: PathBuf,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> io::Result<String> {
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let flag = Arc::clone(&stop.0);
        let lock = lock.pin_for_blocking_task();
        let digests = Arc::clone(&self.digests);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            digests.sha256_with_cancel(&path, || cancelled() || flag.load(Ordering::Relaxed))
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn wrong_source() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "wrong install channel for cache validation",
    )
}

fn check_cancel(cancelled: impl FnOnce() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cache validation cancelled",
        ));
    }
    Ok(())
}

fn has_metadata_entry(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join(INSTALLED_FILE)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn installed_binary(folder: &Path, binary: &str, platform: Platform) -> Option<PathBuf> {
    let suffixes: &[&str] = if platform == Platform::Windows {
        &["", ".cmd", ".exe", ".bat"]
    } else {
        &[""]
    };
    suffixes
        .iter()
        .map(|suffix| folder.join(format!("{binary}{suffix}")))
        .find(|path| path.is_file())
}

pub fn has_required_runtime(spec: GithubSpec, extracted: &Path, tag: &str) -> bool {
    strip_tag_v(tag).is_some_and(|version| {
        spec.required_runtime_paths(version).iter().all(|entry| {
            let path = extracted.join(&entry.path);
            match entry.kind {
                RuntimeKind::Directory => path.is_dir(),
                RuntimeKind::File => path.is_file(),
            }
        })
    })
}

/// A timeout is inconclusive; spawn errors, bad exits and excessive output
/// reject the install. Only the server's own exit is awaited, not pipe EOF
/// (descendants may have inherited the pipes).
pub async fn smoke_github_binary(
    spec: GithubSpec,
    binary: &Path,
    cancelled: impl Fn() -> bool,
) -> io::Result<Option<SmokeVerdict>> {
    smoke_github_binary_with_timeout(spec, binary, cancelled, SMOKE_TIMEOUT).await
}

async fn smoke_github_binary_with_timeout(
    spec: GithubSpec,
    binary: &Path,
    cancelled: impl Fn() -> bool,
    timeout: Duration,
) -> io::Result<Option<SmokeVerdict>> {
    check_cancel(&cancelled)?;
    let deadline = time::sleep(timeout);
    tokio::pin!(deadline);
    let path = binary.to_owned();
    let spawn = tokio::task::spawn_blocking(move || {
        crate::terminate::Tree::spawn(
            Command::new(path)
                .args(spec.smoke_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
    })
    .await
    .map_err(io::Error::other)?;
    let tree = match spawn {
        Ok(tree) => tree,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
        Err(error) => {
            tracing::warn!(
                path = %binary.display(), code = ?error.kind(), error = %error,
                "LSP installer could not launch the server for a smoke check"
            );
            return Ok(None);
        }
    };
    let result = read_smoke_output(&tree, binary, deadline, cancelled).await;
    if !tree.try_finish().is_ok_and(|status| status.is_some()) {
        let _ = tree.terminate(false).await;
    }
    result
}

async fn read_smoke_output(
    tree: &crate::terminate::Tree,
    binary: &Path,
    mut deadline: std::pin::Pin<&mut time::Sleep>,
    cancelled: impl Fn() -> bool,
) -> io::Result<Option<SmokeVerdict>> {
    let (mut stdout, mut stderr) = tree.take_output();
    let (mut stdout_open, mut stderr_open) = (true, true);
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let mut output_size = 0;
    let mut cancel_poll = time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            biased;
            _ = cancel_poll.tick() => check_cancel(&cancelled)?,
            _ = &mut deadline => return Ok(Some(SmokeVerdict::Timeout)),
            read = stdout.read(&mut out), if stdout_open => {
                let count = read?;
                stdout_open = count != 0;
                output_size += count;
            }
            read = stderr.read(&mut err), if stderr_open => {
                let count = read?;
                stderr_open = count != 0;
                output_size += count;
            }
            status = tree.wait_leader() => return Ok(status?.success().then_some(SmokeVerdict::Passed)),
        }
        if output_size > SMOKE_OUTPUT_LIMIT {
            tracing::warn!(
                path = %binary.display(), limit_bytes = SMOKE_OUTPUT_LIMIT, output_bytes = output_size,
                "LSP runtime smoke check exceeded its output limit"
            );
            return Ok(None);
        }
    }
}

#[cfg(test)]
#[path = "validate_tests.rs"]
mod tests;

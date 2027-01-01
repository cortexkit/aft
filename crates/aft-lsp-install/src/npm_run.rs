use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use reqwest::{Client, Url};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time;

use crate::cache_paths::INSTALLED_FILE;
use crate::digest::DigestCache;
use crate::http::{self, check_cancel};
use crate::lock::{remove_if_present, InstallLock};
use crate::npm_select::{self, NpmCandidate, SelectedNpm};
use crate::registry::{Registry, DEFAULT_REGISTRY};
use crate::tables::{Host, InstallSource, NpmSpec, ServerSpec};
use crate::terminate::{self, Tree, QUARANTINE_REASON};
use crate::validate::{
    installed_binary, CacheStatus, CacheValidator, NpmMetadata, ValidatedInstall,
};
use crate::version::{
    grace_cutoff, npm_target, pick_npm_version, validate_pin, NpmTarget, VersionCheck,
};

// npm doesn't tell its parent how far it is, so a slow download and a stuck one
// look the same from here. Only a total is possible, long enough for a slow line.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const INSTALL_TIMEOUT_REASON: &str = "npm install exceeded its 15-minute deadline";
const GROUP_DRAIN_GRACE: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_OUTPUT_LIMIT: usize = 1024 * 1024;
const PROBE_RETRY: TimeDelta = TimeDelta::minutes(5);

#[derive(Clone)]
pub struct NpmInstaller {
    registry: Registry,
    candidates: Arc<[NpmCandidate]>,
    probes: Arc<ProbeCache>,
    #[cfg(any(test, feature = "test-support"))]
    unconfirmed_for_test: bool,
}

pub struct NpmInstallOptions<'a> {
    pub host: Host,
    pub pin: Option<&'a str>,
    pub grace_days: u64,
    pub now: &'a (dyn Fn() -> DateTime<Utc> + Sync),
    /// Called only on a successful registry probe. The coordinator checks the
    /// generation and writes under its settings lock, ignoring an old generation.
    /// On probe failure, a legacy or different-grace record can justify keeping
    /// a validated install, but cannot supply an npm install target.
    pub write_version_check: &'a (dyn Fn(&Path, &VersionCheck) -> io::Result<()> + Sync),
}

#[derive(Debug)]
pub enum NpmOutcome {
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
    /// The coordinator revalidates the cache even on failure: a valid install
    /// can remain after a failed probe, including one made from a safe fallback.
    Failed {
        retry_at: Option<DateTime<Utc>>,
        reason: String,
    },
    Skipped {
        reason: String,
    },
    /// The package lock remains held until host exit; it is unsafe to retry.
    TerminationUnconfirmed {
        reason: &'static str,
    },
    Busy,
}

impl NpmInstaller {
    pub fn new(
        client: Client,
        registry_base: Url,
        candidates: Vec<NpmCandidate>,
    ) -> io::Result<Self> {
        Ok(Self {
            registry: Registry::new(client, registry_base)?,
            candidates: candidates.into(),
            probes: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            unconfirmed_for_test: false,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_unconfirmed_termination_for_test(mut self) -> Self {
        self.unconfirmed_for_test = true;
        self
    }

    pub fn from_environment() -> io::Result<Self> {
        Self::new(
            http::platform_client()?,
            Url::parse(DEFAULT_REGISTRY).map_err(invalid)?,
            npm_select::npm_candidates(),
        )
    }

    /// Attempt once under the package lock. The coordinator owns busy waits
    /// and publication. `before_install` only withdraws the published folder;
    /// it must not do I/O or call back into the installer.
    pub async fn install(
        &self,
        validator: &CacheValidator,
        spec: &ServerSpec,
        options: NpmInstallOptions<'_>,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
        before_install: impl FnOnce() + Send + 'static,
    ) -> io::Result<NpmOutcome> {
        let InstallSource::Npm(npm) = spec.source else {
            return Err(invalid("server is not installed from npm"));
        };
        check_cancel(&cancelled)?;
        let pin = validate_pin(options.pin).map_err(invalid)?;
        if self.candidates.is_empty() {
            return Ok(NpmOutcome::Skipped {
                reason: npm_select::NO_NPM.into(),
            });
        }
        let paths = validator.paths();
        let Some(lock) = InstallLock::try_acquire(paths, npm.package, (options.now)())? else {
            return Ok(NpmOutcome::Busy);
        };
        let current = validator
            .validate_npm_under_lock(
                &lock,
                spec,
                options.host,
                pin,
                (options.now)(),
                cancelled.clone(),
            )
            .await?;
        let mut decision = self
            .resolve_target(npm, &paths.version_check(npm.package), &options, &cancelled)
            .await?;
        check_cancel(&cancelled)?;
        if let CacheStatus::Hit(install) = current {
            match decision.version.as_deref() {
                Some(version) if version == install.version => {
                    return Ok(decision.completed(NpmOutcome::Current {
                        recheck_at: decision.recheck_at,
                    }));
                }
                None if decision.probe_error.is_none() => {
                    if let Some(recheck_at) = decision.recheck_at {
                        return Ok(NpmOutcome::Kept { recheck_at });
                    }
                }
                None if decision.prior.as_deref() == Some(install.version.as_str()) => {
                    if let Some(reason) = &mut decision.probe_error {
                        reason.push_str("; keeping the previously validated install");
                    }
                }
                _ => {}
            }
        }
        let Some(version) = &decision.version else {
            return Ok(decision.completed(NpmOutcome::Skipped {
                reason: decision.no_target.clone(),
            }));
        };

        let selection = npm_select::select(&self.candidates, &cancelled);
        check_cancel(&cancelled)?;
        let selected = match selection {
            Ok(npm) => npm,
            Err(reason) => return Ok(NpmOutcome::Skipped { reason }),
        };
        let cutoff = if pin.is_some() {
            None
        } else {
            match self
                .probes
                .check(&selected, options.now, &cancelled)
                .await?
            {
                Probe::Supported => Some(
                    grace_cutoff((options.now)(), options.grace_days)
                        .to_rfc3339_opts(SecondsFormat::Millis, true),
                ),
                probe => {
                    return Ok(NpmOutcome::Failed {
                        retry_at: probe.retry_at(),
                        reason: npm_select::refusal(&selected.command, npm_select::CUTOFF_FAILED),
                    })
                }
            }
        };

        let install_dir = paths.package(npm.package);
        check_cancel(&cancelled)?;
        before_install();
        ensure_anchor(&install_dir)?;
        let mut command = command(&selected);
        command.current_dir(&install_dir).args([
            "install",
            "--no-save",
            "--ignore-scripts",
            "--silent",
        ]);
        if let Some(cutoff) = cutoff {
            command.arg(format!("--before={cutoff}"));
        }
        command.arg(format!("{}@{version}", npm.package));
        #[cfg(any(test, feature = "test-support"))]
        let unconfirmed_for_test = self.unconfirmed_for_test;
        #[cfg(not(any(test, feature = "test-support")))]
        let unconfirmed_for_test = false;
        let run = run_install(
            command,
            install_dir.clone(),
            lock.pin_for_blocking_task(),
            cancelled.clone(),
            unconfirmed_for_test,
        )
        .await?;
        match run {
            Run::Finished => {}
            Run::Cancelled => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "install cancelled",
                ))
            }
            Run::Failed(reason) => {
                return Ok(NpmOutcome::Failed {
                    retry_at: None,
                    reason,
                })
            }
            Run::TerminationUnconfirmed => {
                return Ok(NpmOutcome::TerminationUnconfirmed {
                    reason: QUARANTINE_REASON,
                })
            }
        }
        check_cancel(&cancelled)?;
        let folder = paths.npm_bin(npm.package);
        let binary = installed_binary(&folder, spec.binary, options.host.platform)
            .ok_or_else(|| invalid(format!("installed npm binary not found: {}", spec.binary)))?;
        let held = lock.pin_for_blocking_task();
        let hash_cancelled = cancelled.clone();
        let sha256 = tokio::task::spawn_blocking(move || {
            let _held = held;
            DigestCache::default().sha256_with_cancel(&binary, &hash_cancelled)
        })
        .await
        .map_err(io::Error::other)??;
        check_cancel(&cancelled)?;
        NpmMetadata {
            version: version.clone(),
            installed_at: (options.now)().to_rfc3339_opts(SecondsFormat::Millis, true),
            sha256: Some(sha256.clone()),
        }
        .write(&install_dir)?;
        Ok(decision.completed(NpmOutcome::Installed {
            install: ValidatedInstall {
                folder,
                version: version.clone(),
                sha256,
            },
            recheck_at: decision.recheck_at,
        }))
    }

    async fn resolve_target(
        &self,
        npm: NpmSpec,
        path: &Path,
        options: &NpmInstallOptions<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Decision> {
        let check = VersionCheck::read(path);
        let now = (options.now)();
        match npm_target(npm, options.pin, check.as_ref(), now, options.grace_days)
            .map_err(invalid)?
        {
            NpmTarget::Pinned(version) => {
                return Ok(Decision {
                    version: Some(version.into()),
                    ..Decision::default()
                })
            }
            NpmTarget::Cached(version) => {
                return Ok(Decision {
                    version: Some(version.into()),
                    recheck_at: check.map(|check| check.recheck_at(now, options.grace_days)),
                    ..Decision::default()
                })
            }
            NpmTarget::Probe => {}
        }
        match self.registry.probe(npm.package, cancelled).await {
            Ok(document) => {
                check_cancel(cancelled)?;
                let now = (options.now)();
                let pick = pick_npm_version(&document, npm, now, options.grace_days);
                let check = VersionCheck::npm(now, pick.version, options.grace_days);
                (options.write_version_check)(path, &check)?;
                Ok(Decision {
                    version: pick.version.map(str::to_owned),
                    recheck_at: Some(check.recheck_at(now, options.grace_days)),
                    no_target: if pick.blocked_by_grace {
                        format!(
                            "all versions are within {}-day grace window",
                            options.grace_days
                        )
                    } else if pick.outside_supported_range {
                        format!(
                            "no {}.x release on the registry",
                            npm.supported_major.expect("range was applied")
                        )
                    } else {
                        "no eligible npm release".into()
                    },
                    ..Decision::default()
                })
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => Ok(Decision {
                version: check
                    .as_ref()
                    .and_then(|check| check.npm_probe_fallback(npm, options.grace_days))
                    .map(str::to_owned),
                prior: check
                    .as_ref()
                    .and_then(|check| check.prior_npm_decision(npm))
                    .map(str::to_owned),
                probe_error: Some(format!("registry probe failed: {error}")),
                ..Decision::default()
            }),
        }
    }
}

#[derive(Default)]
struct Decision {
    version: Option<String>,
    prior: Option<String>,
    recheck_at: Option<DateTime<Utc>>,
    no_target: String,
    probe_error: Option<String>,
}

impl Decision {
    fn completed(&self, outcome: NpmOutcome) -> NpmOutcome {
        match &self.probe_error {
            Some(reason) => NpmOutcome::Failed {
                retry_at: None,
                reason: reason.clone(),
            },
            None => outcome,
        }
    }
}

fn ensure_anchor(cwd: &Path) -> io::Result<()> {
    let path = cwd.join("package.json");
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(error) = file
                .write_all(b"{\"name\":\"aft-lsp-cache\",\"version\":\"0.0.0\",\"private\":true}\n")
            {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_file() => Ok(()),
        Err(error) => Err(error),
    }
}

fn command(npm: &SelectedNpm) -> Command {
    let mut command = Command::new(&npm.command);
    command.stdin(Stdio::null());
    if let Some(cli) = &npm.cli {
        command.arg(cli);
    }
    if let Some(path) = npm_select::prepend_path(&npm.bin_dir) {
        command.env("PATH", path);
    }
    command
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[derive(Clone, Copy)]
enum Probe {
    Supported,
    Unsupported,
    Transient { retry_at: DateTime<Utc> },
}

impl Probe {
    fn retry_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Transient { retry_at } => Some(retry_at),
            _ => None,
        }
    }
}

#[derive(PartialEq)]
struct Identity {
    size: u64,
    mtime: SystemTime,
}

fn identity(path: &Path) -> Option<Identity> {
    let meta = fs::metadata(path).ok()?;
    Some(Identity {
        size: meta.len(),
        mtime: meta.modified().ok()?,
    })
}

struct ProbeEntry {
    identity: Option<Identity>,
    result: tokio::sync::Mutex<Option<Probe>>,
}

type ProbeKey = (PathBuf, Option<PathBuf>);

#[derive(Default)]
struct ProbeCache(Mutex<HashMap<ProbeKey, Arc<ProbeEntry>>>);

impl ProbeCache {
    async fn check(
        &self,
        npm: &SelectedNpm,
        now: &(dyn Fn() -> DateTime<Utc> + Sync),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Probe> {
        let key = (npm.command.clone(), npm.cli.clone());
        let identity = identity(npm.cli.as_deref().unwrap_or(&npm.command));
        let entry = {
            let mut entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
            let entry = entries.entry(key).or_insert_with(|| {
                Arc::new(ProbeEntry {
                    identity: None,
                    result: Default::default(),
                })
            });
            if entry.identity != identity {
                *entry = Arc::new(ProbeEntry {
                    identity,
                    result: Default::default(),
                });
            }
            Arc::clone(entry)
        };
        let mut slot = tokio::select! {
            biased;
            () = terminate::cancelled(cancelled) => return Err(cancel_error()),
            slot = entry.result.lock() => slot,
        };
        if let Some(result) = *slot {
            let fresh = result
                .retry_at()
                .map_or_else(|| entry.identity.is_some(), |at| now() < at);
            if fresh {
                return Ok(result);
            }
        }
        let result = match probe_cutoff(npm, cancelled).await {
            Ok(true) => Probe::Supported,
            Ok(false) => Probe::Unsupported,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(_) => Probe::Transient {
                retry_at: now()
                    .checked_add_signed(PROBE_RETRY)
                    .unwrap_or(DateTime::<Utc>::MAX_UTC),
            },
        };
        *slot = Some(result);
        Ok(result)
    }
}

async fn probe_cutoff(
    npm: &SelectedNpm,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> io::Result<bool> {
    check_cancel(cancelled)?;
    let tree = Tree::spawn(
        command(npm)
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let (mut stdout, mut stderr) = tree.take_output();
    let probe = async {
        let (status, version, _) = tokio::try_join!(
            tree.wait_leader(),
            bounded_output(&mut stdout, true),
            bounded_output(&mut stderr, false)
        )?;
        let major = std::str::from_utf8(&version)
            .ok()
            .and_then(|output| output.split_whitespace().next())
            .and_then(npm_select::version_major);
        match (status.success(), major) {
            (true, Some(major)) => Ok(major >= 7),
            _ => Err(invalid("npm --version did not report a version")),
        }
    };
    let result = tokio::select! {
        biased;
        () = terminate::cancelled(cancelled) => Err(cancel_error()),
        result = time::timeout(PROBE_TIMEOUT, probe) => result.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "npm --version exceeded 5 s"))),
    };
    if !tree.try_finish().is_ok_and(|status| status.is_some()) {
        let _ = tree.terminate(false).await;
    }
    result
}

async fn bounded_output(reader: &mut (impl AsyncRead + Unpin), keep: bool) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut block = [0; 8192];
    let mut total = 0;
    loop {
        let count = reader.read(&mut block).await?;
        if count == 0 {
            return Ok(kept);
        }
        total += count;
        if total > PROBE_OUTPUT_LIMIT {
            return Err(invalid("npm --version output exceeded 1 MiB"));
        }
        if keep {
            kept.extend_from_slice(&block[..count]);
        }
    }
}

#[derive(Debug)]
enum Run {
    Finished,
    Cancelled,
    Failed(String),
    TerminationUnconfirmed,
}

fn cancel_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "install cancelled")
}

#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// If the runtime is dropped after spawn, a child may still be writing.
/// Retain the guard unless the whole tree's exit was verified.
struct ProcessLock(Option<InstallLock>);

impl ProcessLock {
    fn confirm(&mut self) {
        self.0.take();
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        if let Some(lock) = self.0.take() {
            lock.retain();
        }
    }
}

async fn run_install(
    mut command: Command,
    install_dir: PathBuf,
    lock: InstallLock,
    cancelled: impl Fn() -> bool + Send + Sync + 'static,
    unconfirmed_for_test: bool,
) -> io::Result<Run> {
    let stop = CancelOnDrop::default();
    let flag = Arc::clone(&stop.0);
    let cancelled = move || flag.load(Ordering::Relaxed) || cancelled();
    tokio::spawn(async move {
        check_cancel(&cancelled)?;
        let tree = Tree::spawn_prepared(command.stdout(Stdio::null()).stderr(Stdio::null()), || {
            // npm updates in place. The old entrypoint can keep its digest
            // even while npm rewrites its dependencies. Withdraw the old
            // certificate before any writes, but keep it if npm never runs.
            let previous = NpmMetadata::read(&install_dir);
            remove_if_present(&install_dir.join(INSTALLED_FILE))?;
            Ok(|| previous.map_or(Ok(()), |meta| meta.write(&install_dir)))
        })?;
        let guard = ProcessLock(Some(lock));
        let deadline = time::Instant::now() + INSTALL_TIMEOUT;
        let (mut result, mut interrupted) = tokio::select! {
            biased;
            () = terminate::cancelled(&cancelled) => (Run::Cancelled, true),
            status = tree.wait_leader() => match status {
                Ok(status) if status.success() => (Run::Finished, false),
                Ok(status) => (Run::Failed(format!("npm install exited with {status}")), false),
                Err(error) => (Run::Failed(format!("could not wait for npm install: {error}")), true),
            },
            () = time::sleep_until(deadline) => (Run::Failed(INSTALL_TIMEOUT_REASON.into()), true),
        };
        let mut confirmed = tree.try_finish().is_ok_and(|status| status.is_some());
        if !confirmed && matches!(result, Run::Finished) {
            // npm can exit successfully before its descendants finish writing.
            let drain_deadline = (time::Instant::now() + GROUP_DRAIN_GRACE).min(deadline);
            tokio::select! {
                biased;
                () = terminate::cancelled(&cancelled) => {
                    result = Run::Cancelled;
                    interrupted = true;
                }
                () = time::sleep_until(deadline) => {
                    result = Run::Failed(INSTALL_TIMEOUT_REASON.into());
                    interrupted = true;
                }
                drained = tree.wait_for_exit(drain_deadline) => {
                    confirmed = drained;
                    if !drained {
                        result = Run::Failed("npm install exited before its process group".into());
                    }
                }
            }
        }
        let confirmed = confirmed || tree.terminate(true).await;
        // The fixture still terminates the real child; only confirmation is faulted.
        Ok(finish_install(guard, result, confirmed && !(interrupted && unconfirmed_for_test)))
    }).await.map_err(io::Error::other)?
}

fn finish_install(mut guard: ProcessLock, result: Run, confirmed: bool) -> Run {
    if confirmed {
        guard.confirm();
        result
    } else {
        Run::TerminationUnconfirmed
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cache_paths::CachePaths;
    use std::os::unix::fs::PermissionsExt;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_750_000_000, 0).unwrap()
    }

    #[test]
    fn npm_unconfirmed_termination_keeps_lock_and_guard() {
        let root = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(root.path());
        let package = "fixture";
        let lock = InstallLock::try_acquire(&paths, package, now())
            .unwrap()
            .unwrap();
        let before = fs::read(paths.install_lock(package)).unwrap();
        let outcome = finish_install(ProcessLock(Some(lock)), Run::Cancelled, false);
        assert!(matches!(outcome, Run::TerminationUnconfirmed));
        assert_eq!(fs::read(paths.install_lock(package)).unwrap(), before);
        // A stale-looking owner record alone would not block this long.
        let written: DateTime<Utc> = fs::metadata(paths.install_lock(package))
            .unwrap()
            .modified()
            .unwrap()
            .into();
        assert!(
            InstallLock::try_acquire(&paths, package, written + TimeDelta::hours(1))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn npm_spawn_failure_preserves_the_previous_certificate() {
        let root = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(root.path());
        let lock = InstallLock::try_acquire(&paths, "fixture", now())
            .unwrap()
            .unwrap();
        let install_dir = paths.package("fixture");
        let previous = NpmMetadata {
            version: "1.0.0".into(),
            installed_at: now().to_rfc3339(),
            sha256: Some("9".repeat(64)),
        };
        previous.write(&install_dir).unwrap();
        let certificate = install_dir.join(INSTALLED_FILE);
        let before = fs::read(&certificate).unwrap();
        let command = Command::new(root.path().join("does-not-exist"));

        let error = run_install(command, install_dir, lock, || false, false)
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(certificate).unwrap(), before);
    }

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn npm_cutoff_cache_retries_transient_and_rechecks_size_or_mtime() {
        let root = tempfile::tempdir().unwrap();
        let command = root.path().join("npm");
        let log = root.path().join("probe.log");
        let body = format!("echo probe >> '{}'\nexit 1", log.display());
        script(&command, &body);
        let npm = SelectedNpm {
            command: command.clone(),
            cli: None,
            bin_dir: root.path().into(),
        };
        let cache = ProbeCache::default();
        let first = cache.check(&npm, &now, &|| false).await.unwrap();
        assert_eq!(first.retry_at(), Some(now() + TimeDelta::minutes(5)));
        cache
            .check(&npm, &|| now() + TimeDelta::seconds(299), &|| false)
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
        let second = cache
            .check(&npm, &|| now() + TimeDelta::minutes(5), &|| false)
            .await
            .unwrap();
        assert_eq!(second.retry_at(), Some(now() + TimeDelta::minutes(10)));
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);

        script(&command, "echo 6.0.0");
        let stamp = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(&command, stamp).unwrap();
        assert!(matches!(
            cache.check(&npm, &now, &|| false).await.unwrap(),
            Probe::Unsupported
        ));
        script(&command, "echo 9.0.0");
        filetime::set_file_mtime(&command, stamp).unwrap();
        assert!(matches!(
            cache.check(&npm, &now, &|| false).await.unwrap(),
            Probe::Unsupported
        ));
        filetime::set_file_mtime(
            &command,
            filetime::FileTime::from_unix_time(1_700_000_001, 0),
        )
        .unwrap();
        assert!(matches!(
            cache.check(&npm, &now, &|| false).await.unwrap(),
            Probe::Supported
        ));
        script(&command, "echo 6.0.0 # changed size");
        filetime::set_file_mtime(
            &command,
            filetime::FileTime::from_unix_time(1_700_000_001, 0),
        )
        .unwrap();
        assert!(matches!(
            cache.check(&npm, &now, &|| false).await.unwrap(),
            Probe::Unsupported
        ));
    }

    #[tokio::test]
    async fn npm_cutoff_refuses_oversize_output_and_a_stall() {
        let root = tempfile::tempdir().unwrap();
        let command = root.path().join("npm");
        let npm = SelectedNpm {
            command: command.clone(),
            cli: None,
            bin_dir: root.path().into(),
        };
        for redirect in ["", " >&2"] {
            script(
                &command,
                &format!("echo 10.1.0; exec head -c 1048577 /dev/zero{redirect}"),
            );
            let err = probe_cutoff(&npm, &|| false).await.unwrap_err();
            assert!(err.to_string().contains("exceeded 1 MiB"), "{err}");
        }
        script(&command, "exec sleep 60");
        time::pause();
        let probe = tokio::spawn(async move { probe_cutoff(&npm, &|| false).await });
        tokio::task::yield_now().await;
        time::advance(PROBE_TIMEOUT).await;
        let err = probe.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}

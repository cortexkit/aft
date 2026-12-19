use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::{Duration, SystemTime};

use aft_lsp_install::cache_paths::{CachePaths, FAILED_FILE, INSTALLED_FILE};
use aft_lsp_install::lock::InstallLock;
use aft_lsp_install::tables::{server, Arch, Host, InstallSource, Layout, Platform};
use aft_lsp_install::validate::{
    CacheStatus, CacheValidator, GithubFailureMarker, GithubMetadata, SmokeVerdict,
    LOCK_TIMEOUT_REASON,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use tokio::time::{self, Instant};

const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const HOST: Host = Host {
    platform: Platform::Linux,
    arch: Arch::X64,
};

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

fn put(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn put_npm_metadata(dir: &Path, version: &str) {
    put(
        &dir.join(INSTALLED_FILE),
        json!({"version": version, "installedAt": "2026-02-01T00:00:00.000Z", "sha256": ABC})
            .to_string(),
    );
}

fn put_gh_metadata(dir: &Path, version: &str, digest: &str, layout: &str) {
    put(&dir.join(INSTALLED_FILE), json!({"version": version, "installedAt": "2026-02-01T00:00:00.000Z", "sha256": digest, "binarySha256": digest, "layout": layout, "smoke": {"binarySha256": digest, "verdict": "passed"}}).to_string());
}

#[tokio::test]
async fn absent_install_validation_creates_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path().join("absent"));
    let validator = CacheValidator::new(paths.clone());
    for spec in [server("vue").unwrap(), server("clangd").unwrap()] {
        assert_eq!(
            validator
                .validate(spec, HOST, None, now(), || false)
                .await
                .unwrap(),
            CacheStatus::Miss
        );
        assert!(!paths.root().exists());
    }
}

#[tokio::test]
async fn absent_github_payload_observes_guard_only_and_legacy_locks_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("clangd").unwrap();
    let key = spec.pin_key();
    let now = now();
    fs::create_dir_all(paths.package(key)).unwrap();
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(paths.install_guard(key))
        .unwrap();
    guard.try_lock().unwrap();
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Busy
    );
    assert!(!paths.install_lock(key).exists());
    assert!(!paths.binaries().exists());
    guard.unlock().unwrap();
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );

    let key = server("tinymist").unwrap().pin_key();
    let lock = paths.install_lock(key);
    let legacy = format!("{}\n2026-02-01T00:00:00.000Z\nlegacy\n", std::process::id());
    put(&lock, &legacy);
    let spec = server("tinymist").unwrap();
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Busy
    );
    let late = DateTime::<Utc>::from(fs::metadata(&lock).unwrap().modified().unwrap())
        + TimeDelta::minutes(31);
    assert_eq!(
        validator
            .validate(spec, HOST, None, late, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert_eq!(fs::read_to_string(lock).unwrap(), legacy);
    assert!(!paths.install_guard(key).exists());
    assert!(!paths.binaries().exists());
}

#[tokio::test]
async fn mismatched_npm_cache_is_quarantined_without_moving_the_lock_or_guard() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("vue").unwrap();
    let key = spec.pin_key();
    let now = now();
    let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let lock = paths.install_lock(key);
    let raw = fs::read(&lock).unwrap();
    let dir = paths.package(key);
    put_npm_metadata(&dir, "1.2.3");
    put(&paths.npm_bin(key).join(spec.binary), b"wrong binary");
    put(&paths.version_check(key), b"version check");
    put(&dir.join("package.json"), b"anchor");

    assert_eq!(
        validator
            .validate_npm_under_lock(&owner, spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert_eq!(fs::read(&lock).unwrap(), raw);
    assert!(paths.install_guard(key).is_file());
    assert!(!paths.npm_bin(key).exists());
    let dest = paths
        .packages()
        .join(".quarantine/%40vue%2Flanguage-server")
        .join(now.timestamp_millis().to_string());
    assert_eq!(
        fs::read(dest.join("node_modules/.bin").join(spec.binary)).unwrap(),
        b"wrong binary"
    );
    for entry in [".aft-installed", ".aft-version-check", "package.json"] {
        assert!(dest.join(entry).is_file());
    }
    for entry in [".aft-installing", ".aft-installing.guard"] {
        assert!(!dest.join(entry).exists());
    }

    drop(owner);
    let writer = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let binary = paths.npm_bin(key).join(spec.binary);
    put(&binary, b"abc");
    put_npm_metadata(&dir, "1.2.4");
    assert_ne!(fs::read(&lock).unwrap(), raw);
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Busy
    );
    assert_eq!(fs::read(&binary).unwrap(), b"abc");
    drop(writer);
    assert!(
        matches!(validator.validate(spec, HOST, None, now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.version == "1.2.4" && hit.sha256 == ABC)
    );
}

#[tokio::test]
async fn mismatched_github_cache_is_quarantined_without_moving_the_repo_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("tinymist").unwrap();
    let key = spec.pin_key();
    let now = now();
    let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let lock = paths.install_lock(key);
    let raw = fs::read(&lock).unwrap();
    let install = paths.github(spec.id);
    let binary = paths.github_bin(spec.id).join(spec.binary);
    put(&binary, b"wrong binary");
    put_gh_metadata(&install, "v1.2.3", ABC, "standalone");
    put(&paths.version_check(key), b"repo probe");
    assert_eq!(
        validator
            .validate_github_under_lock(&owner, spec, HOST, now, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert_eq!(fs::read(&lock).unwrap(), raw);
    assert!(paths.install_guard(key).is_file());
    assert_eq!(fs::read(paths.version_check(key)).unwrap(), b"repo probe");
    assert!(!install.exists());
    let dest = paths
        .binaries()
        .join(".quarantine/tinymist")
        .join(now.timestamp_millis().to_string());
    assert_eq!(
        fs::read(dest.join("bin/tinymist")).unwrap(),
        b"wrong binary"
    );
    assert!(dest.join(INSTALLED_FILE).is_file());

    drop(owner);
    let writer = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    put(&binary, b"abc");
    put_gh_metadata(&install, "v1.2.4", ABC, "standalone");
    assert_ne!(fs::read(&lock).unwrap(), raw);
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Busy
    );
    assert_eq!(fs::read(&binary).unwrap(), b"abc");
    drop(writer);
    assert!(
        matches!(validator.validate(spec, HOST, None, now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.version == "v1.2.4" && hit.sha256 == ABC)
    );
}

#[tokio::test]
async fn control_only_folders_are_not_quarantined_and_failure_backoff_survives() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let npm = server("vue").unwrap();
    let github = server("clangd").unwrap();
    let now = now();
    let probe_path = paths.version_check(npm.pin_key());
    let fail_path = paths.github(github.id).join(FAILED_FILE);
    let probe =
        br#"{"last_checked":"2026-02-01T00:00:00.000Z","latest_eligible":"1.0.0","graceDays":7}"#;
    let fail =
        json!({"release": "v1.2.3", "sha256": ABC, "error": "failed", "at": now.to_rfc3339()})
            .to_string();
    put(&probe_path, probe);
    put(&fail_path, &fail);
    for spec in [npm, github] {
        assert_eq!(
            validator
                .validate(spec, HOST, None, now, || false)
                .await
                .unwrap(),
            CacheStatus::Miss
        );
    }
    assert_eq!(fs::read(probe_path).unwrap(), probe);
    assert_eq!(fs::read_to_string(fail_path).unwrap(), fail);
    assert!(!paths.packages().join(".quarantine").exists());
    assert!(!paths.binaries().join(".quarantine").exists());
    let marker = GithubFailureMarker::read(&paths.github(github.id)).unwrap();
    assert!(marker.blocks_retry(now, None));
    assert!(marker.blocks_retry(now, Some("1.2.3")));
    assert_eq!(
        marker.retry_at(now, Some("v1.2.3")),
        Some(now + TimeDelta::hours(6))
    );
    assert!(!marker.blocks_retry(now, Some("v1.2.4")));
    assert!(!marker.blocks_retry(now + TimeDelta::hours(6), None));
}

#[tokio::test]
async fn checksum_valid_sdk_must_also_be_allowed_without_quarantining_a_policy_miss() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("typescript-sdk").unwrap();
    let key = spec.pin_key();
    let now = now();
    put(&paths.npm_bin(key).join(spec.binary), b"abc");
    put_npm_metadata(&paths.package(key), "6.0.0");
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert!(!paths.packages().join(".quarantine").exists());
    assert!(
        matches!(validator.validate(spec, HOST, Some("6.0.0"), now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.version == "6.0.0")
    );
}

#[tokio::test]
async fn a_certified_distribution_still_needs_its_runtime_files_and_layout() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("clangd").unwrap();
    let InstallSource::Github(github) = spec.source else {
        unreachable!()
    };
    let version = "v1.2.3";
    let dir = paths.github(spec.id);
    let now = now();
    let bin = paths.github_binary(spec.id, spec.binary, github, HOST.platform, Some(version));
    put(&bin, b"abc");
    put_gh_metadata(&dir, version, ABC, "distribution");
    let runtime = paths
        .github_extracted(spec.id)
        .join("clangd_1.2.3/lib/clang");
    fs::create_dir_all(&runtime).unwrap();
    assert!(
        matches!(validator.validate(spec, HOST, None, now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.folder == bin.parent().unwrap())
    );
    fs::remove_dir(&runtime).unwrap();
    assert_eq!(
        validator
            .validate(spec, HOST, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert!(!dir.exists());

    put(&paths.github_bin(spec.id).join(spec.binary), b"abc");
    put_gh_metadata(&dir, version, ABC, "standalone");
    assert_eq!(
        validator
            .validate(spec, HOST, None, now + TimeDelta::milliseconds(1), || false)
            .await
            .unwrap(),
        CacheStatus::Miss
    );
    assert!(!dir.exists());
}

#[tokio::test]
async fn legacy_github_digest_is_preserved_as_archive_digest_after_smoke() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("tinymist").unwrap();
    let host = Host::detect().unwrap();
    let now = now();
    let dir = paths.github(spec.id);
    let version = "v1.2.3";
    let folder = paths.github_bin(spec.id);
    let (binary, script) = if cfg!(windows) {
        (
            folder.join("tinymist.cmd"),
            "@echo off\r\necho smoked>\"%~f0.smoke\"\r\nexit /b 0\r\n",
        )
    } else {
        (
            folder.join("tinymist"),
            "#!/bin/sh\nprintf smoked > \"$0.smoke\"\n",
        )
    };
    put(&binary, script);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let legacy = json!({"version": version, "sha256": ABC});
    put(&dir.join(INSTALLED_FILE), legacy.to_string());
    let sha256 = format!("{:x}", Sha256::digest(script.as_bytes()));
    assert!(
        matches!(validator.validate(spec, host, None, now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.sha256 == sha256 && hit.folder == folder)
    );
    let migrated: Value =
        serde_json::from_slice(&fs::read(dir.join(INSTALLED_FILE)).unwrap()).unwrap();
    assert_eq!(migrated["sha256"], sha256);
    assert_eq!(migrated["binarySha256"], sha256);
    assert_eq!(migrated["archiveSha256"], ABC);
    assert_eq!(migrated["layout"], "standalone");
    assert_eq!(
        migrated["smoke"],
        json!({"binarySha256": sha256, "verdict": "passed"})
    );
    let meta = GithubMetadata::read(&dir).unwrap();
    assert_eq!(meta.layout, Some(Layout::Standalone));
    assert_eq!(meta.archive_digest_for(version), Some(ABC));
    assert_eq!(meta.archive_digest_for("1.2.3"), None);
    assert_eq!(meta.smoke.unwrap().verdict, SmokeVerdict::Passed);
    let marker = folder.join(format!(
        "{}.smoke",
        binary.file_name().unwrap().to_string_lossy()
    ));
    assert!(marker.is_file());
    fs::remove_file(&marker).unwrap();
    assert!(matches!(
        validator
            .validate(spec, host, None, now, || false)
            .await
            .unwrap(),
        CacheStatus::Hit(_)
    ));
    assert!(!marker.exists());
}

#[tokio::test(start_paused = true)]
async fn busy_wait_polls_after_a_second_and_validates_the_new_install() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("vue").unwrap();
    let key = spec.pin_key();
    let now = now();
    let started = Instant::now();
    let writer = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let writer = tokio::spawn(async move {
        time::sleep(Duration::from_millis(500)).await;
        put(&paths.npm_bin(key).join(spec.binary), b"abc");
        put_npm_metadata(&paths.package(key), "1.2.3");
        drop(writer);
    });
    let status = validator
        .wait_for_cache(spec, HOST, None, || now, || false)
        .await
        .unwrap();
    writer.await.unwrap();
    assert!(matches!(status, CacheStatus::Hit(hit) if hit.sha256 == ABC));
    assert_eq!(started.elapsed().as_secs(), 1);
}

#[tokio::test(start_paused = true)]
async fn busy_wait_times_out_at_ten_minutes_without_touching_payload() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("vue").unwrap();
    let key = spec.pin_key();
    let now = now();
    let started = Instant::now();
    let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let binary = paths.npm_bin(key).join(spec.binary);
    put(&binary, b"unverified payload");
    assert_eq!(
        validator
            .wait_for_cache(spec, HOST, None, || now, || false)
            .await
            .unwrap(),
        CacheStatus::LockTimeout
    );
    assert!((Duration::from_secs(600)..Duration::from_secs(601)).contains(&started.elapsed()));
    assert_eq!(
        LOCK_TIMEOUT_REASON,
        "install lock held by another process for 10 minutes"
    );
    assert_eq!(fs::read(binary).unwrap(), b"unverified payload");
    assert!(!paths.packages().join(".quarantine").exists());
    drop(owner);
}

#[tokio::test(start_paused = true)]
async fn dropping_a_busy_wait_does_not_leave_a_background_validator() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let validator = CacheValidator::new(paths.clone());
    let spec = server("vue").unwrap();
    let key = spec.pin_key();
    let now = now();
    let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let binary = paths.npm_bin(key).join(spec.binary);
    put(&binary, b"partial install");
    let mut wait = Box::pin(validator.wait_for_cache(spec, HOST, None, || now, || false));
    tokio::select! {
        biased;
        status = &mut wait => panic!("wait unexpectedly settled: {status:?}"),
        _ = std::future::ready(()) => {}
    }
    drop(wait);
    drop(owner);
    time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fs::read(binary).unwrap(), b"partial install");
    assert!(!paths.install_lock(key).exists());
    assert!(!paths.packages().join(".quarantine").exists());
}

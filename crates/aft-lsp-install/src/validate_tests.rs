use super::*;
use crate::tables::server;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[tokio::test]
async fn legacy_github_digest_is_preserved_as_archive_digest_after_smoke() {
    const ARCHIVE_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let mut validator = CacheValidator::new(paths.clone());
    // The test checks metadata migration, not how quickly a fresh process starts.
    // Leave room for first-exec scanning on Windows without changing the product budget.
    validator.smoke_timeout = Duration::from_secs(30);
    let spec = server("tinymist").unwrap();
    let host = Host::detect().unwrap();
    let now = DateTime::<Utc>::from(std::time::SystemTime::now());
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
    fs::create_dir_all(&folder).unwrap();
    fs::write(&binary, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let legacy = json!({"version": version, "sha256": ARCHIVE_SHA});
    fs::write(dir.join(INSTALLED_FILE), legacy.to_string()).unwrap();
    let sha256 = format!("{:x}", Sha256::digest(script.as_bytes()));
    assert!(
        matches!(validator.validate(spec, host, None, now, || false).await.unwrap(), CacheStatus::Hit(hit) if hit.sha256 == sha256 && hit.folder == folder)
    );
    let migrated: Value =
        serde_json::from_slice(&fs::read(dir.join(INSTALLED_FILE)).unwrap()).unwrap();
    assert_eq!(migrated["sha256"], sha256);
    assert_eq!(migrated["binarySha256"], sha256);
    assert_eq!(migrated["archiveSha256"], ARCHIVE_SHA);
    assert_eq!(migrated["layout"], "standalone");
    assert_eq!(
        migrated["smoke"],
        json!({"binarySha256": sha256, "verdict": "passed"})
    );
    let meta = GithubMetadata::read(&dir).unwrap();
    assert_eq!(meta.layout, Some(Layout::Standalone));
    assert_eq!(meta.archive_digest_for(version), Some(ARCHIVE_SHA));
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

//! Immutable executable files shared by tests that need a named fixture.

#![allow(dead_code)]

use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[path = "image_cache.rs"]
pub mod image_cache;

const CACHE_ROOT: &str = "aft-test-executables";

fn cache_root() -> PathBuf {
    std::env::temp_dir().join(CACHE_ROOT)
}

pub fn cache_path(root: &Path, bytes: &[u8], name: &str) -> PathBuf {
    let mut digest = Sha256::new();
    digest.update(b"mode:755\0");
    digest.update(bytes);
    root.join(format!("{:x}", digest.finalize())).join(name)
}

/// Return the immutable cache path for these executable bytes.
///
/// Publishing by hard link is atomic and refuses to replace an existing path,
/// so concurrent test processes either share one inode or verify the winner.
pub fn cached_executable(bytes: &[u8]) -> io::Result<PathBuf> {
    cached_executable_named(
        bytes,
        if cfg!(windows) {
            "executable.exe"
        } else {
            "executable"
        },
    )
}

/// Return the content-addressed executable under a caller-required basename.
pub fn cached_executable_named(bytes: &[u8], name: &str) -> io::Result<PathBuf> {
    cached_executable_named_in(&cache_root(), bytes, name)
}

/// Cache an executable inside a fixture root that must remain visible to a sandbox.
pub fn cached_executable_named_in(root: &Path, bytes: &[u8], name: &str) -> io::Result<PathBuf> {
    validate_name(name)?;
    let result = publish_executable(root, bytes, name);
    match result {
        // Another language's cache pruner can claim an old identity between
        // lookup and refresh. Republish once rather than exposing that race.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            publish_executable(root, bytes, name)
        }
        result => result,
    }
}

/// Warm a new executable at its final path under the publication lock.
/// Use a separate root from un-warmed publishers: a cache hit must mean the
/// same warmup already succeeded. Warmup failure removes the new entry.
pub fn cached_executable_named_in_with_warmup(
    root: &Path,
    bytes: &[u8],
    name: &str,
    warm: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    validate_name(name)?;
    publish_with_pruner_and_warmup(root, bytes, name, image_cache::prune, warm)
}

fn validate_name(name: &str) -> io::Result<()> {
    if Path::new(name).file_name().and_then(|value| value.to_str()) != Some(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cached executable name must be one path component",
        ));
    }
    Ok(())
}

fn publish_executable(root: &Path, bytes: &[u8], name: &str) -> io::Result<PathBuf> {
    publish_with_pruner(root, bytes, name, image_cache::prune)
}

pub fn publish_with_pruner(
    root: &Path,
    bytes: &[u8],
    name: &str,
    prune: impl Fn(&Path, &Path, std::time::SystemTime) -> io::Result<()>,
) -> io::Result<PathBuf> {
    publish_with_pruner_and_warmup(root, bytes, name, prune, |_| Ok(()))
}

fn publish_with_pruner_and_warmup(
    root: &Path,
    bytes: &[u8],
    name: &str,
    prune: impl Fn(&Path, &Path, std::time::SystemTime) -> io::Result<()>,
    warm: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("publish.lock"))?;
    lock.lock()?;
    let path = cache_path(root, bytes, name);
    let directory = path.parent().expect("cache path has a parent");
    if path.exists() {
        verify_cached(&path, bytes)?;
        image_cache::refresh(directory)?;
        return Ok(path);
    }

    let cache_root = root;
    fs::create_dir_all(path.parent().expect("cache path has a parent"))?;
    let pending_dir = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(cache_root)?;
    let pending = pending_dir.path().join("executable");
    write_executable_with_mode(&pending, bytes, 0o755)?;
    #[cfg(target_os = "linux")]
    aft_store::sync::sync_all(&OpenOptions::new().read(true).open(&pending)?, &pending)?;
    // Windows requires a writable handle for FlushFileBuffers.
    #[cfg(not(target_os = "linux"))]
    aft_store::sync::sync_all(&OpenOptions::new().write(true).open(&pending)?, &pending)?;

    match fs::hard_link(&pending, &path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    verify_cached(&path, bytes)?;
    if let Err(error) = warm(&path) {
        fs::remove_file(&path)?;
        return Err(error);
    }
    image_cache::refresh(directory)?;
    prune(root, directory, std::time::SystemTime::now())?;
    Ok(path)
}

/// Make a named fixture resolve to an already cached executable without copying it.
///
/// The link is the fast path. Hosted Windows shards stage the shared fixture
/// on another drive than the test temp dir, so the hard link fails with
/// `CrossesDevices`; that falls back to a copy. `fs::copy` preserves the
/// permission bits, so the copy stays executable on Unix, and Windows runs
/// `.exe` files by extension anyway.
pub fn link_cached_path(source: &Path, destination: &Path) -> io::Result<PathBuf> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    link_or_copy(source, destination, |source, destination| {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(source, destination);
        #[cfg(windows)]
        return fs::hard_link(source, destination);
    })
}

/// Run `link`, falling back to a copy when source and destination span volumes.
fn link_or_copy(
    source: &Path,
    destination: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    match link(source, destination) {
        Ok(()) => Ok(destination.to_path_buf()),
        Err(error) if crate::cross_volume::is_cross_device(&error) => {
            fs::copy(source, destination)?;
            Ok(destination.to_path_buf())
        }
        Err(error) => Err(error),
    }
}

/// Make a named fixture resolve to the shared executable without copying it.
pub fn link_cached_executable(destination: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    link_cached_executable_with(destination, bytes, cached_executable, link_cached_path)
}

pub fn link_cached_executable_with(
    destination: &Path,
    bytes: &[u8],
    mut lookup: impl FnMut(&[u8]) -> io::Result<PathBuf>,
    mut link: impl FnMut(&Path, &Path) -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    for attempt in 0..2 {
        let cached = lookup(bytes)?;
        let result = link(&cached, destination).and_then(|path| {
            // Unix symlink creation succeeds even when its target vanished.
            fs::metadata(&cached)?;
            Ok(path)
        });
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound && attempt == 0 => {
                let _ = fs::remove_file(destination);
            }
            result => return result,
        }
    }
    unreachable!()
}

/// Executing an executable while any process still has it open for writing can fail
/// with `ETXTBSY` (text file busy) on Linux. A short-lived writer process keeps test-thread forks
/// from inheriting the staged file's write descriptor before it is renamed.
pub fn write_executable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_executable_with_mode(path, bytes, 0o755)
}

/// Publish a staged executable with the requested Unix permission bits.
pub fn write_executable_with_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    static NEXT_TEMPORARY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let (temporary_path, file) = loop {
        let temporary_path = parent.join(format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            NEXT_TEMPORARY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => break (temporary_path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    drop(file);

    let write_result = write_staged_bytes(&temporary_path, bytes);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(&temporary_path, fs::Permissions::from_mode(mode)) {
            let _ = fs::remove_file(&temporary_path);
            return Err(error);
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    if let Err(error) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn write_staged_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::process::{Command, Stdio};

    let mut writer = Command::new("/bin/sh")
        .args(["-c", "/bin/cat > \"$1\"", "aft-test-executable-writer"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let write_result = writer
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("test executable writer has no stdin"))
        .and_then(|mut stdin| stdin.write_all(bytes));
    let status = writer.wait()?;
    write_result?;
    if !status.success() {
        return Err(io::Error::other("test executable writer process failed"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_staged_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(bytes)
}

fn verify_cached(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() || fs::read(path)? != bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "content-addressed test executable is invalid: {}",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o755 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cached test executable is not mode 0755: {}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn executable_cache_refreshes_hits_and_prunes_on_publication() {
        let root = tempfile::tempdir().unwrap();
        let bytes = b"#!/bin/sh\nexit 0\n";
        let mut usage = image_cache::Usage::default();
        usage.live_pids = Some([std::process::id()].into());
        let publish = |bytes: &[u8]| {
            publish_with_pruner(root.path(), bytes, "executable", |root, current, now| {
                image_cache::prune_with_usage(root, current, now, false, &usage)
            })
        };
        let old = publish(bytes).unwrap();
        let stale_time = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        let stale = filetime::FileTime::from_system_time(stale_time);
        filetime::set_file_mtime(old.parent().unwrap(), stale).unwrap();
        assert_eq!(publish(bytes).unwrap(), old);
        assert!(
            fs::metadata(old.parent().unwrap())
                .unwrap()
                .modified()
                .unwrap()
                > stale_time
        );
        let abandoned = root.path().join("f".repeat(64));
        fs::create_dir(&abandoned).unwrap();
        filetime::set_file_mtime(&abandoned, stale).unwrap();
        publish(b"another image").unwrap();
        assert!(old.exists());
        assert!(!abandoned.exists());
    }

    #[test]
    fn executable_cache_republishes_when_entry_disappears_before_linking() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("fixture");
        let cache = root.path().join("cache");
        let mut links = 0;
        let path = link_cached_executable_with(
            &destination,
            b"#!/bin/sh\nexit 0\n",
            |bytes| cached_executable_named_in(&cache, bytes, "executable"),
            |source, destination| {
                links += 1;
                if links == 1 {
                    fs::remove_dir_all(source.parent().unwrap())?;
                }
                link_cached_path(source, destination)
            },
        )
        .unwrap();
        assert_eq!(links, 2);
        assert_eq!(fs::read(&path).unwrap(), b"#!/bin/sh\nexit 0\n");
        #[cfg(unix)]
        assert!(std::process::Command::new(path).status().unwrap().success());
    }

    #[test]
    fn executable_cache_warms_once_at_final_owner_writable_path() {
        let root = tempfile::tempdir().unwrap();
        let warmed = std::cell::RefCell::new(Vec::new());
        let bytes = b"private shim image bytes";
        let daemon = root.path().join("daemon-image");
        fs::write(&daemon, bytes).unwrap();
        let image = cached_executable_named_in_with_warmup(root.path(), bytes, "aft", |path| {
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(path.file_name().unwrap(), "aft");
            assert_eq!(path.parent().unwrap().parent().unwrap(), root.path());
            assert!(!fs::metadata(path).unwrap().permissions().readonly());
            OpenOptions::new().write(true).open(path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_ne!(
                    fs::metadata(path).unwrap().ino(),
                    fs::metadata(&daemon).unwrap().ino(),
                    "a sandbox write regression must not corrupt the daemon image"
                );
            }
            warmed.borrow_mut().push(path.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(*warmed.borrow(), vec![image.clone()]);
        let cached = cached_executable_named_in_with_warmup(root.path(), bytes, "aft", |_| {
            panic!("a cached executable must not be warmed again")
        })
        .unwrap();
        assert_eq!(cached, image);
    }

    #[test]
    fn executable_cache_failed_warmup_is_not_reused() {
        let root = tempfile::tempdir().unwrap();
        let bytes = b"private shim image bytes";
        let path = cache_path(root.path(), bytes, "aft");
        let attempts = std::cell::Cell::new(0);
        let error = cached_executable_named_in_with_warmup(root.path(), bytes, "aft", |_| {
            attempts.set(attempts.get() + 1);
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "injected warmup failure",
            ))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected warmup failure");
        assert_eq!(attempts.get(), 1, "warmup errors must not be retried");
        assert!(!path.exists(), "a failed warmup must not be cached");
        let warmed = std::cell::Cell::new(false);
        let retry = cached_executable_named_in_with_warmup(root.path(), bytes, "aft", |_| {
            warmed.set(true);
            Ok(())
        })
        .unwrap();
        assert_eq!(retry, path);
        assert!(warmed.get(), "the republished image must finish warmup");
    }

    #[test]
    fn link_falls_back_to_a_copy_across_volumes() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let bytes = b"fake server bytes";
        fs::write(&source, bytes).unwrap();
        let destination = root.path().join("bin").join("fake-lsp-server");
        // `link_cached_path` creates the destination parent before linking;
        // mirror that setup so the seam under test sees the same layout.
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        // Hosted Windows stages the shared fixture on another drive than the
        // test temp dir, so the fast link fails with `CrossesDevices`.
        let linked = link_or_copy(&source, &destination, |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .unwrap();
        assert_eq!(linked, destination);
        assert_eq!(
            fs::read(&destination).unwrap(),
            bytes,
            "the cross-volume fallback must copy the fixture"
        );
        // Any other link failure still refuses instead of copying.
        let elsewhere = root.path().join("elsewhere");
        let error = link_or_copy(&source, &elsewhere, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected link failure",
            ))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            !elsewhere.exists(),
            "a refused link must not leave a copy behind"
        );
    }
}

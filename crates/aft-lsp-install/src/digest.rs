use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use aft_base::native_stat::{FileIdentity, NativeStat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCHEMA: u32 = 1;

#[derive(Clone, Deserialize, Serialize)]
struct DigestRecord {
    schema: u32,
    stamp: String,
    sha256: String,
}

impl DigestRecord {
    fn matches(&self, stamp: &str) -> bool {
        self.schema == SCHEMA && self.stamp == stamp && is_sha256(&self.sha256)
    }
}

pub fn is_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn sidecar_path(binary: &Path) -> PathBuf {
    let mut name = binary.as_os_str().to_os_string();
    name.push(".digest.json");
    PathBuf::from(name)
}

#[derive(Eq, PartialEq)]
enum Observation {
    Native {
        stamp: String,
        reusable: bool,
    },
    // Platforms without a stable identity still check for detectable changes
    // during the read, but these fields never authorize digest reuse.
    Unstamped {
        size: u64,
        modified: Option<SystemTime>,
    },
}

impl Observation {
    fn read(file: &File, path: &Path) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        if let Ok(stat) = NativeStat::read_open_file(file, path) {
            let identity = match stat.identity {
                FileIdentity::Unix { dev, ino, .. } => Some((dev, u128::from(ino))),
                FileIdentity::Windows { volume, id, .. } => Some((volume, u128::from_le_bytes(id))),
                FileIdentity::StrictOnly { .. } => None,
            };
            if let Some((device, file_id)) = identity {
                return Ok(Self::Native {
                    stamp: format!(
                        "{device}:{file_id}:{}:{}:{}",
                        stat.size, stat.modified_ns, stat.changed_ns
                    ),
                    reusable: stat.reuse_supported,
                });
            }
        }
        Ok(Self::Unstamped {
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn reusable_stamp(&self) -> Option<&str> {
        match self {
            Self::Native {
                stamp,
                reusable: true,
            } => Some(stamp),
            _ => None,
        }
    }
}

/// Per-installer digest memo. A hit is proof about bytes, not proof that the
/// install metadata, runtime files, locks, or version policy are still valid.
#[derive(Default)]
pub struct DigestCache {
    memo: Mutex<HashMap<PathBuf, DigestRecord>>,
}

impl DigestCache {
    pub fn sha256(&self, path: &Path) -> io::Result<String> {
        self.sha256_with_cancel(path, || false)
    }

    pub fn sha256_with_cancel(
        &self,
        path: &Path,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<String> {
        check_cancel(&cancelled)?;
        self.digest_with(path, |file| {
            let mut sha = Sha256::new();
            let mut buffer = vec![0; 128 * 1024];
            loop {
                check_cancel(&cancelled)?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                sha.update(&buffer[..count]);
            }
            check_cancel(&cancelled)?;
            Ok(format!("{:x}", sha.finalize()))
        })
    }

    fn digest_with(
        &self,
        path: &Path,
        hash: impl FnOnce(&mut File) -> io::Result<String>,
    ) -> io::Result<String> {
        let mut file = open_regular(path)?;
        let before = Observation::read(&file, path)?;
        let sidecar = sidecar_path(path);
        if let Some(stamp) = before.reusable_stamp() {
            let cached = self
                .memo
                .lock()
                .unwrap()
                .get(path)
                .filter(|record| record.matches(stamp))
                .cloned();
            let cached = cached.or_else(|| {
                let record: DigestRecord =
                    serde_json::from_slice(&fs::read(&sidecar).ok()?).ok()?;
                record.matches(stamp).then_some(record)
            });
            if let Some(record) = cached {
                confirm_unchanged(path, &file, &before)?;
                let result = record.sha256.clone();
                self.memo.lock().unwrap().insert(path.to_path_buf(), record);
                return Ok(result);
            }
        }

        let sha256 = hash(&mut file)?;
        confirm_unchanged(path, &file, &before)?;
        if let Some(stamp) = before.reusable_stamp() {
            let record = DigestRecord {
                schema: SCHEMA,
                stamp: stamp.to_owned(),
                sha256: sha256.clone(),
            };
            if let Ok(bytes) = serde_json::to_vec(&record) {
                // A read-only cache can still be verified without a sidecar.
                let _ = atomic_write(&sidecar, &bytes, AtomicWriteDurability::None);
            }
            self.memo.lock().unwrap().insert(path.to_path_buf(), record);
        }
        Ok(sha256)
    }
}

fn open_regular(path: &Path) -> io::Result<File> {
    // npm may install a symlink to its CLI. Observe the target, whose bytes
    // are what the resolver actually runs, rather than the symlink metadata.
    if !path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    File::open(path)
}

fn confirm_unchanged(path: &Path, file: &File, before: &Observation) -> io::Result<()> {
    // Checking the same open handle detects in-place edits. Reopening the
    // path also catches replacement or a changed symlink target.
    let current = open_regular(path)?;
    if Observation::read(file, path)? != *before || Observation::read(&current, path)? != *before {
        return Err(io::Error::other(format!(
            "file changed while hashing: {}",
            path.display()
        )));
    }
    Ok(())
}

fn check_cancel(cancelled: impl FnOnce() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "hash cancelled"));
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;
    use filetime::{set_file_mtime, FileTime};

    const ABC_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const CHILD_BINARY: &str = "AFT_TEST_DIGEST_SIDECAR_BINARY";

    #[test]
    fn same_size_rewrite_with_restored_mtime_is_rehashed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        fs::write(&bin, "abc").unwrap();
        let original_mtime = FileTime::from_unix_time(1_750_000_000, 0);
        set_file_mtime(&bin, original_mtime).unwrap();
        let memo = DigestCache::default();
        assert_eq!(memo.sha256(&bin).unwrap(), ABC_SHA);
        let sidecar = sidecar_path(&bin);
        let old_sidecar = fs::read(&sidecar).unwrap();

        fs::write(&bin, "def").unwrap();
        set_file_mtime(&bin, original_mtime).unwrap();
        let metadata = fs::metadata(&bin).unwrap();
        assert_eq!(metadata.len(), 3);
        assert_eq!(
            FileTime::from_last_modification_time(&metadata),
            original_mtime
        );

        // A fresh cache must reject the old disk record; a live memo must
        // also stop serving the old digest after the disk record is removed.
        let fresh = DigestCache::default();
        let expected = format!("{:x}", Sha256::digest(b"def"));
        assert_eq!(fresh.sha256(&bin).unwrap(), expected);
        assert_ne!(fs::read(&sidecar).unwrap(), old_sidecar);
        fs::remove_file(sidecar).unwrap();
        assert_eq!(memo.sha256(&bin).unwrap(), expected);
    }

    #[test]
    fn identity_change_during_hash_never_writes_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        fs::write(&bin, "abc").unwrap();
        let digest = DigestCache::default().digest_with(&bin, |opened| {
            let mut input = Vec::new();
            opened.read_to_end(&mut input).unwrap();
            fs::write(&bin, "replacement").unwrap();
            Ok(format!("{:x}", Sha256::digest(input)))
        });
        assert!(digest
            .unwrap_err()
            .to_string()
            .contains("changed while hashing"));
        assert!(!sidecar_path(&bin).exists());
    }

    #[test]
    fn valid_sidecar_avoids_rehash_in_a_new_process() {
        if let Some(binary) = std::env::var_os(CHILD_BINARY) {
            let digest = DigestCache::default()
                .digest_with(Path::new(&binary), |_| {
                    panic!("a matching sidecar must not read the binary bytes");
                })
                .unwrap();
            assert_eq!(digest, ABC_SHA);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server.exe");
        fs::write(&bin, "abc").unwrap();
        assert_eq!(DigestCache::default().sha256(&bin).unwrap(), ABC_SHA);
        let sidecar: DigestRecord =
            serde_json::from_slice(&fs::read(sidecar_path(&bin)).unwrap()).unwrap();
        assert_eq!(sidecar.schema, 1);

        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "digest::tests::valid_sidecar_avoids_rehash_in_a_new_process",
            ])
            .env(CHILD_BINARY, &bin)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "fresh process did not verify the sidecar: {stdout}\n{stderr}"
        );
    }
}

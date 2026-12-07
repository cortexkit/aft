use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use aft_base::native_stat::{FileIdentity, NativeStat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Version 1 sidecars did not distinguish racy digests from reusable ones.
const SCHEMA: u32 = 2;
// Even filesystems that store fine-grained times can update them from a
// coarse clock. Allow up to two seconds, the granularity of FAT write times.
const STAT_RACE_MARGIN: Duration = Duration::from_secs(2);

#[derive(Clone, Deserialize, Serialize)]
struct DigestRecord {
    schema: u32,
    stamp: String,
    sha256: String,
    reusable: bool,
}

impl DigestRecord {
    fn matches(&self, stamp: &str) -> bool {
        self.schema == SCHEMA && self.reusable && self.stamp == stamp && is_sha256(&self.sha256)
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
        reuse_supported: bool,
        latest_ns: i128,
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
            if let Some(observation) = Self::from_native(stat) {
                return Ok(observation);
            }
        }
        Ok(Self::Unstamped {
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn from_native(stat: NativeStat) -> Option<Self> {
        let (device, file_id) = match stat.identity {
            FileIdentity::Unix { dev, ino, .. } => (dev, u128::from(ino)),
            FileIdentity::Windows { volume, id, .. } => (volume, u128::from_le_bytes(id)),
            FileIdentity::StrictOnly { .. } => return None,
        };
        Some(Self::Native {
            stamp: format!(
                "{device}:{file_id}:{}:{}:{}",
                stat.size, stat.modified_ns, stat.changed_ns
            ),
            reuse_supported: stat.reuse_supported,
            latest_ns: stat.modified_ns.max(stat.changed_ns),
        })
    }

    fn cache_stamp(&self, observed_at: SystemTime) -> Option<(&str, bool)> {
        match self {
            Self::Native {
                stamp,
                reuse_supported: true,
                latest_ns,
            } => {
                let cutoff_ns = observed_at
                    .duration_since(UNIX_EPOCH + STAT_RACE_MARGIN)
                    .ok()
                    .map(|age| age.as_nanos() as i128);
                Some((stamp, cutoff_ns.is_some_and(|cutoff| *latest_ns < cutoff)))
            }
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
        // Take the time before reading: a slow hash must not make an
        // initially racy stamp eligible for reuse.
        self.digest_with(path, SystemTime::now(), Observation::read, |file| {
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
        observed_at: SystemTime,
        observe: impl Fn(&File, &Path) -> io::Result<Observation>,
        hash: impl FnOnce(&mut File) -> io::Result<String>,
    ) -> io::Result<String> {
        let mut file = open_regular(path)?;
        let before = observe(&file, path)?;
        let sidecar = sidecar_path(path);
        let stamp = before.cache_stamp(observed_at);
        if let Some((stamp, true)) = stamp {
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
                confirm_unchanged(path, &file, &before, &observe)?;
                let result = record.sha256.clone();
                self.memo.lock().unwrap().insert(path.to_path_buf(), record);
                return Ok(result);
            }
        }

        let sha256 = hash(&mut file)?;
        confirm_unchanged(path, &file, &before, &observe)?;
        if let Some((stamp, reusable)) = stamp {
            let record = DigestRecord {
                schema: SCHEMA,
                stamp: stamp.to_owned(),
                sha256: sha256.clone(),
                reusable,
            };
            if let Ok(bytes) = serde_json::to_vec(&record) {
                // A read-only cache can still be verified without a sidecar.
                let _ = atomic_write(&sidecar, &bytes, AtomicWriteDurability::None);
            }
            if reusable {
                self.memo.lock().unwrap().insert(path.to_path_buf(), record);
            }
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

fn confirm_unchanged(
    path: &Path,
    file: &File,
    before: &Observation,
    observe: impl Fn(&File, &Path) -> io::Result<Observation>,
) -> io::Result<()> {
    // Checking the same open handle detects in-place edits. Reopening the
    // path also catches replacement or a changed symlink target.
    let current = open_regular(path)?;
    if observe(file, path)? != *before || observe(&current, path)? != *before {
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
    const TICK: Duration = Duration::from_secs(1_750_000_000);

    fn observation(modified_ns: i128, changed_ns: i128) -> Observation {
        Observation::from_native(NativeStat {
            identity: FileIdentity::Unix {
                dev: 1,
                ino: 2,
                birth: None,
            },
            size: 3,
            modified_ns,
            changed_ns,
            mode: 0,
            reuse_supported: true,
        })
        .unwrap()
    }

    fn hash_file(file: &mut File) -> io::Result<String> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    fn settled_time(path: &Path) -> SystemTime {
        let stat = NativeStat::read_open_file(&File::open(path).unwrap(), path).unwrap();
        let latest_ns = u64::try_from(stat.modified_ns.max(stat.changed_ns)).unwrap();
        UNIX_EPOCH + Duration::from_nanos(latest_ns) + Duration::from_secs(3)
    }

    #[test]
    fn same_size_rewrite_with_restored_mtime_is_rehashed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        fs::write(&bin, "abc").unwrap();
        let original_mtime = FileTime::from_unix_time(TICK.as_secs() as i64 - 60, 0);
        set_file_mtime(&bin, original_mtime).unwrap();
        // Both writes land in the same change-time tick, even on a host
        // whose real filesystem would distinguish the two writes.
        let observe = |_: &File, _: &Path| {
            Ok(observation(
                i128::from(original_mtime.unix_seconds()) * 1_000_000_000,
                TICK.as_nanos() as i128,
            ))
        };
        let memo = DigestCache::default();
        let racy = UNIX_EPOCH + TICK + Duration::from_millis(1);
        assert_eq!(
            memo.digest_with(&bin, racy, observe, hash_file).unwrap(),
            ABC_SHA
        );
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

        // A racy record must stay unusable even after the clock advances.
        let settled = UNIX_EPOCH + TICK + Duration::from_secs(3);
        let fresh = DigestCache::default();
        let expected = format!("{:x}", Sha256::digest(b"def"));
        assert_eq!(
            fresh
                .digest_with(&bin, settled, observe, hash_file)
                .unwrap(),
            expected
        );
        assert_ne!(fs::read(&sidecar).unwrap(), old_sidecar);
        // The original memo must not return the racy digest either.
        fs::remove_file(sidecar).unwrap();
        assert_eq!(
            memo.digest_with(&bin, settled, observe, hash_file).unwrap(),
            expected
        );
    }

    #[test]
    fn both_timestamps_must_predate_the_margin() {
        let now = UNIX_EPOCH + TICK + Duration::from_secs(2);
        let cutoff_ns = TICK.as_nanos() as i128;
        let old = cutoff_ns - 1;

        assert!(matches!(
            observation(old, old).cache_stamp(now),
            Some((_, true))
        ));
        for recent in [
            cutoff_ns,
            cutoff_ns + 1_000_000_000,
            cutoff_ns + 3_000_000_000,
        ] {
            for (modified, changed) in [(old, recent), (recent, old)] {
                assert!(matches!(
                    observation(modified, changed).cache_stamp(now),
                    Some((_, false))
                ));
            }
        }
    }

    #[test]
    fn legacy_sidecar_is_rehashed_even_after_the_margin() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        fs::write(&bin, "def").unwrap();
        let tick_ns = TICK.as_nanos() as i128;
        let observe = |_: &File, _: &Path| Ok(observation(tick_ns, tick_ns));
        let settled = UNIX_EPOCH + TICK + Duration::from_secs(3);
        let sidecar = sidecar_path(&bin);
        let legacy = serde_json::json!({
            "schema": 1,
            "stamp": format!("1:2:3:{tick_ns}:{tick_ns}"),
            "sha256": ABC_SHA,
        });
        fs::write(&sidecar, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let expected = format!("{:x}", Sha256::digest(b"def"));
        assert_eq!(
            DigestCache::default()
                .digest_with(&bin, settled, observe, hash_file)
                .unwrap(),
            expected
        );
        let record: DigestRecord = serde_json::from_slice(&fs::read(sidecar).unwrap()).unwrap();
        assert_eq!(record.sha256, expected);
        assert!(record.reusable);
    }

    #[test]
    fn identity_change_during_hash_never_writes_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        fs::write(&bin, "abc").unwrap();
        let digest = DigestCache::default().digest_with(
            &bin,
            SystemTime::now(),
            Observation::read,
            |opened| {
                let mut input = Vec::new();
                opened.read_to_end(&mut input).unwrap();
                fs::write(&bin, "replacement").unwrap();
                Ok(format!("{:x}", Sha256::digest(input)))
            },
        );
        assert!(digest
            .unwrap_err()
            .to_string()
            .contains("changed while hashing"));
        assert!(!sidecar_path(&bin).exists());
    }

    #[test]
    fn valid_sidecar_avoids_rehash_in_a_new_process() {
        if let Some(binary) = std::env::var_os(CHILD_BINARY) {
            let binary = Path::new(&binary);
            let digest = DigestCache::default()
                .digest_with(binary, settled_time(binary), Observation::read, |_| {
                    panic!("a matching sidecar must not read the binary bytes");
                })
                .unwrap();
            assert_eq!(digest, ABC_SHA);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server.exe");
        fs::write(&bin, "abc").unwrap();
        assert_eq!(
            DigestCache::default()
                .digest_with(&bin, settled_time(&bin), Observation::read, hash_file)
                .unwrap(),
            ABC_SHA
        );
        let sidecar: DigestRecord =
            serde_json::from_slice(&fs::read(sidecar_path(&bin)).unwrap()).unwrap();
        assert_eq!(sidecar.schema, SCHEMA);
        assert!(sidecar.reusable);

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

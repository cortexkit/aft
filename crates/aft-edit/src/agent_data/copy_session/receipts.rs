use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::{plan::Plan, Done, Error};
use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::fs_lock::{self, AcquireError, LockGuard};

const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
// Room for both stores' entry limits in digests and checkpoint guards, not blobs.
const MAX_RECEIPT_BYTES: u64 = 4 * 1024 * 1024;

pub(super) struct Receipt {
    _lock: LockGuard,
    path: PathBuf,
    fingerprint: String,
    pub pending: bool,
    pub done: Option<Done>,
    pub plan: Option<Plan>,
}

#[derive(Serialize, Deserialize)]
struct Record<T, P> {
    fingerprint: String,
    done: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<P>,
}

impl Receipt {
    pub(super) fn save_pending(&self, plan: &Plan) -> Result<(), Error> {
        self.save(None, Some(plan))
    }

    pub(super) fn save_done(&self, done: &Done) -> Result<(), Error> {
        self.save(Some(done), None)
    }

    fn save(&self, done: Option<&Done>, plan: Option<&Plan>) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&Record {
            fingerprint: self.fingerprint.clone(),
            done,
            plan,
        })
        .map_err(|error| Error::Unavailable(error.to_string()))?;
        if bytes.len() as u64 > MAX_RECEIPT_BYTES {
            return Err(Error::Unavailable("copy receipt size limit".into()));
        }
        atomic_write(&self.path, &bytes, AtomicWriteDurability::FileAndDirectory)
            .map_err(unavailable)
    }
}

pub(super) fn open(root: &Path, key: &str, request: &[u8]) -> Result<Receipt, Error> {
    let dir = root.join("copy-session-receipts");
    crate::durable_dir::create_private_durable_dir(&dir).map_err(unavailable)?;
    let key = blake3::hash(key.as_bytes()).to_hex();
    let path = dir.join(format!("{key}.json"));
    let lock =
        match fs_lock::try_acquire_until(&path.with_extension("lock"), std::time::Instant::now()) {
            Ok(lock) => lock,
            Err(AcquireError::Timeout) => return Err(Error::Busy),
            Err(error) => return Err(Error::Unavailable(error.to_string())),
        };
    let now = SystemTime::now();
    prune_expired(&dir, &path, now);
    let fingerprint = blake3::hash(request).to_hex().to_string();
    let record = match crate::interrupted_storage::owned_metadata(&path) {
        Ok(meta) if expired(&meta, now) => {
            std::fs::remove_file(&path).map_err(unavailable)?;
            None
        }
        Ok(meta) if meta.is_file() && meta.len() <= MAX_RECEIPT_BYTES => {
            let record: Record<Done, Plan> =
                serde_json::from_slice(&std::fs::read(&path).map_err(unavailable)?)
                    .map_err(|error| Error::Unavailable(error.to_string()))?;
            if record.fingerprint != fingerprint {
                return Err(Error::Conflict);
            }
            Some(record)
        }
        Ok(_) => return Err(Error::Unavailable("invalid copy receipt".into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(unavailable(error)),
    };
    let pending = record.as_ref().is_some_and(|record| record.done.is_none());
    let (done, plan) = record.map_or((None, None), |record| (record.done, record.plan));
    Ok(Receipt {
        _lock: lock,
        path,
        fingerprint,
        pending,
        done,
        plan,
    })
}

fn expired(meta: &std::fs::Metadata, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= RETENTION)
}

fn prune_expired(dir: &Path, current: &Path, now: SystemTime) {
    let Ok(items) = std::fs::read_dir(dir) else {
        return;
    };
    for item in items.flatten() {
        let path = item.path();
        if path == current
            || path.extension().is_none_or(|ext| ext != "json")
            || !item
                .metadata()
                .is_ok_and(|meta| meta.is_file() && expired(&meta, now))
        {
            continue;
        }
        if let Ok(_lock) =
            fs_lock::try_acquire_until(&path.with_extension("lock"), std::time::Instant::now())
        {
            // A different request may have refreshed the record since the scan.
            if std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_file() && expired(&meta, now))
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn unavailable(error: io::Error) -> Error {
    Error::Unavailable(error.to_string())
}

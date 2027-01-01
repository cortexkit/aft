use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::cache_paths::CachePaths;
#[cfg(any(unix, windows))]
use crate::lock::pid_alive;
use crate::lock::{claim_record, new_token, record_age_ms, remove_if_present, STALE_MS};

pub const PASS_WINDOW: Duration = Duration::from_secs(60);
const STAMP_FILE: &str = "last-lsp-autoinstall.json";
const LOCK_FILE: &str = "last-lsp-autoinstall.json.lock";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stamp {
    last_run_ms: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Owner {
    pid: u32,
    started_ms: i64,
    token: String,
}

pub enum PassClaim {
    Claimed(PassLease),
    Busy { retry_at: DateTime<Utc> },
}

/// Keeps the machine-wide pass record live until the pass settles. Passing
/// this lease's stamp to a later claim lets the same coordinator start a
/// follow-up pass inside the window without bypassing a peer's lock.
pub struct PassLease {
    path: PathBuf,
    owner: Owner,
}

impl PassLease {
    pub fn try_acquire(
        paths: &CachePaths,
        now: DateTime<Utc>,
        window: Duration,
        own_stamp: Option<DateTime<Utc>>,
    ) -> io::Result<PassClaim> {
        fs::create_dir_all(paths.root())?;
        let stamp_path = paths.root().join(STAMP_FILE);
        let recent_stamp = || {
            let stamp: Stamp = serde_json::from_slice(&fs::read(&stamp_path).ok()?).ok()?;
            let last_run = DateTime::from_timestamp_millis(stamp.last_run_ms)?;
            let is_ours = own_stamp.is_some_and(|own| own.timestamp_millis() == stamp.last_run_ms);
            (!is_ours
                && u128::from(now.timestamp_millis().abs_diff(stamp.last_run_ms))
                    < window.as_millis())
            .then(|| add_window(last_run, window))
        };
        if let Some(retry_at) = recent_stamp() {
            return Ok(PassClaim::Busy { retry_at });
        }

        let path = paths.root().join(LOCK_FILE);
        let owner = Owner {
            pid: std::process::id(),
            started_ms: now.timestamp_millis(),
            token: new_token()?,
        };
        let record = serde_json::to_vec(&owner)?;
        if !claim_record(&path, &record)? {
            if !lock_is_stale(&path, now)? {
                return Ok(PassClaim::Busy {
                    retry_at: add_window(now, window),
                });
            }
            remove_if_present(&path)?;
            if !claim_record(&path, &record)? {
                return Ok(PassClaim::Busy {
                    retry_at: add_window(now, window),
                });
            }
        }
        let lease = Self { path, owner };
        if let Some(retry_at) = recent_stamp() {
            return Ok(PassClaim::Busy { retry_at });
        }
        let stamp = format!("{{\"lastRunMs\":{}}}\n", now.timestamp_millis());
        atomic_write(&stamp_path, stamp.as_bytes(), AtomicWriteDurability::None)?;
        Ok(PassClaim::Claimed(lease))
    }

    pub fn stamp(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.owner.started_ms).expect("derived from DateTime")
    }
}

impl Drop for PassLease {
    fn drop(&mut self) {
        if read_owner(&self.path).is_some_and(|current| {
            current.pid == self.owner.pid && current.token == self.owner.token
        }) {
            if let Err(error) = remove_if_present(&self.path) {
                log::warn!(
                    "LSP installer: could not release {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}

fn read_owner(path: &Path) -> Option<Owner> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn lock_is_stale(path: &Path, now: DateTime<Utc>) -> io::Result<bool> {
    if record_age_ms(path, now)?.is_none_or(|age| age >= STALE_MS) {
        return Ok(true);
    }
    #[cfg(any(unix, windows))]
    if read_owner(path).is_some_and(|owner| !pid_alive(owner.pid)) {
        return Ok(true);
    }
    Ok(false)
}

fn add_window(now: DateTime<Utc>, window: Duration) -> DateTime<Utc> {
    TimeDelta::from_std(window)
        .ok()
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

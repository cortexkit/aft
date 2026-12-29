//! The computer-wide local history boundary. Only configuration commits touch disk.

use std::cell::Cell;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::error::AftError;
use crate::fs_lock::AdvisoryLockGuard;

#[cfg(test)]
mod tests;

const RECORD: &str = "history-boundary.json";
const LOCK: &str = ".history-boundary.lock";
const RECORD_LIMIT: u64 = 512;
const OFF: u64 = 1;
const KNOWN_ON: u64 = 2;
const READ_FAILED: u64 = 4;
const RETRY_OFF_WRITE: u64 = 8;

/// A storage token, not the public per-path generation reported by edit_history.
/// Keep it absent in all saved history from a store that has never toggled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryGeneration(u128);

impl HistoryGeneration {
    pub(super) const INVALID: Self = Self(u128::MAX);

    pub fn is_initial(&self) -> bool {
        self.0 == 0
    }

    fn fresh() -> io::Result<Self> {
        let mut bytes = [0; 16];
        loop {
            getrandom::fill(&mut bytes).map_err(io::Error::other)?;
            let token = Self(u128::from_ne_bytes(bytes));
            if !token.is_initial() && token != Self::INVALID {
                return Ok(token);
            }
        }
    }
}

impl Serialize for HistoryGeneration {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:032x}", self.0))
    }
}

impl<'de> Deserialize<'de> for HistoryGeneration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() != 32 || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(de::Error::custom("invalid history boundary generation"));
        }
        u128::from_str_radix(&text, 16)
            .map(Self)
            .map_err(de::Error::custom)
    }
}

enum ReadRecord {
    Missing,
    Valid(Record),
    Malformed,
}

fn open_lock(storage: &Path) -> io::Result<AdvisoryLockGuard> {
    super::create_private_durable_dir(storage)?;
    let path = storage.join(LOCK);
    crate::production_storage::refuse_write(&path)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let deadline = super::locks::namespace_wait_deadline();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(AdvisoryLockGuard::from_locked_file(file)),
            Err(fs::TryLockError::Error(error)) => return Err(error),
            Err(fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "history boundary stayed busy",
                    ));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }
    }
}

fn read_record(path: &Path) -> io::Result<ReadRecord> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ReadRecord::Missing),
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(io::Error::other("history boundary is not a regular file")),
        Err(e) => return Err(e),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(RECORD_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(io::Error::other("history boundary exceeds its read limit"));
    }
    Ok(match serde_json::from_slice::<Record>(&bytes) {
        Ok(record)
            if !record.generation.is_initial()
                && record.generation != HistoryGeneration::INVALID =>
        {
            ReadRecord::Valid(record)
        }
        _ => ReadRecord::Malformed,
    })
}

fn write_record(path: &Path, record: Record) -> io::Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    if FAIL_WRITE.get() {
        return Err(io::Error::other(
            "injected local history boundary write failure",
        ));
    }
    crate::production_storage::refuse_write(path)?;
    atomic_write(
        path,
        &serde_json::to_vec(&record)?,
        AtomicWriteDurability::FileAndDirectory,
    )
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static FAIL_WRITE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_history_boundary_write_failure_for_test<R>(run: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FAIL_WRITE.set(self.0);
        }
    }
    let _reset = Reset(FAIL_WRITE.replace(true));
    run()
}

/// Immutable policy pinned before entering the store. Offloads re-enter the
/// scope with this same value, rather than looking up a new policy.
#[derive(Clone, Copy, Debug)]
pub struct HistoryAdmission {
    host_enabled: bool,
    boundary: Published,
    copy: bool,
}

impl HistoryAdmission {
    pub(crate) fn legacy(enabled: bool) -> Self {
        Self {
            host_enabled: enabled,
            boundary: Published {
                flags: KNOWN_ON,
                ..Published::default()
            },
            copy: false,
        }
    }

    pub fn for_running_copy(mut self) -> Self {
        self.copy = true;
        self
    }

    pub fn generation(self) -> HistoryGeneration {
        self.boundary.generation
    }

    pub fn require_named(self) -> Result<(), AftError> {
        if !self.host_enabled || (self.boundary.off() && self.boundary.flags & READ_FAILED == 0) {
            return Err(AftError::BackupsDisabled);
        }
        if !self.boundary.enabled() {
            return Err(AftError::UndoHistoryUnavailable);
        }
        Ok(())
    }

    pub fn require_generation(self) -> Result<HistoryGeneration, AftError> {
        if self.host_enabled && self.boundary.flags & READ_FAILED != 0 {
            return Err(AftError::UndoHistoryUnavailable);
        }
        self.require_named()?;
        Ok(self.generation())
    }

    pub(super) fn can_append(self, current: Self) -> bool {
        self.copy || (!current.boundary.off() && self.generation() == current.generation())
    }
}

thread_local! {
    static ADMISSION: Cell<Option<HistoryAdmission>> = const { Cell::new(None) };
    static APPEND_REFUSED: Cell<bool> = const { Cell::new(false) };
    #[cfg(any(test, feature = "test-support"))]
    static UNSCOPED: Cell<usize> = const { Cell::new(0) };
}

struct RestoreScope(Option<HistoryAdmission>, bool);

impl Drop for RestoreScope {
    fn drop(&mut self) {
        ADMISSION.set(self.0);
        APPEND_REFUSED.set(self.1);
    }
}

pub fn with_history_admission<R>(admission: HistoryAdmission, run: impl FnOnce() -> R) -> R {
    let _scope = RestoreScope(
        ADMISSION.replace(Some(admission)),
        APPEND_REFUSED.replace(false),
    );
    run()
}

pub fn current_history_admission() -> Option<HistoryAdmission> {
    ADMISSION.get()
}

pub(crate) fn admission_or(fallback: impl FnOnce() -> HistoryAdmission) -> HistoryAdmission {
    current_history_admission().unwrap_or_else(|| {
        #[cfg(any(test, feature = "test-support"))]
        UNSCOPED.set(UNSCOPED.get() + 1);
        fallback()
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn unscoped_history_accesses_for_test() -> usize {
    UNSCOPED.get()
}

pub(super) fn mark_append_refused() {
    if current_history_admission().is_some() {
        APPEND_REFUSED.set(true);
    }
}

pub fn history_append_refused() -> bool {
    APPEND_REFUSED.get()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    enabled: bool,
    generation: HistoryGeneration,
}

/// A verified base switch, or instructions for an approved source that could
/// not supply a switch. Missing context never changes a known state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundarySetting {
    On,
    Off,
    Keep,
    Unusable,
}

#[derive(Clone, Copy, Debug, Default)]
struct Published {
    generation: HistoryGeneration,
    flags: u64,
}

impl Published {
    fn off(self) -> bool {
        self.flags & OFF != 0
    }

    fn enabled(self) -> bool {
        self.flags & KNOWN_ON != 0 && !self.off()
    }
}

/// Shared by the stores for a storage root in one process. Serialize commit
/// calls with the config barrier; requests only read an in-memory publication.
#[derive(Debug, Default)]
pub struct HistoryBoundary {
    revision: AtomicU64,
    low: AtomicU64,
    high: AtomicU64,
    flags: AtomicU64,
}

impl HistoryBoundary {
    fn published(&self) -> Published {
        // A commit owns the config barrier. The revision lets readers take a
        // consistent snapshot of both halves without taking another lock.
        loop {
            let revision = self.revision.load(SeqCst);
            let low = self.low.load(SeqCst);
            let high = self.high.load(SeqCst);
            let flags = self.flags.load(SeqCst);
            if revision & 1 == 0 && revision == self.revision.load(SeqCst) {
                return Published {
                    generation: HistoryGeneration((u128::from(high) << 64) | u128::from(low)),
                    flags,
                };
            }
            std::hint::spin_loop();
        }
    }

    fn publish(&self, value: Published) {
        self.revision.fetch_add(1, SeqCst);
        self.low.store(value.generation.0 as u64, SeqCst);
        self.high.store((value.generation.0 >> 64) as u64, SeqCst);
        self.flags.store(value.flags, SeqCst);
        self.revision.fetch_add(1, SeqCst);
    }

    pub fn admit(&self, host_enabled: bool) -> HistoryAdmission {
        HistoryAdmission {
            host_enabled,
            boundary: self.published(),
            copy: false,
        }
    }

    pub fn needs_read_retry(&self) -> bool {
        self.published().flags & READ_FAILED != 0
    }

    /// Call under the config barrier, never with an agent lease, stack lock,
    /// or copy fence. The source must return `None` for a superseded candidate.
    /// Re-evaluate the approved source after acquiring the record lock.
    pub fn commit(
        &self,
        storage: &Path,
        mut approved: impl FnMut() -> Option<BoundarySetting>,
    ) -> io::Result<()> {
        self.commit_using(storage, &mut approved, read_record, write_record)
    }

    fn commit_using(
        &self,
        storage: &Path,
        approved: &mut impl FnMut() -> Option<BoundarySetting>,
        read: impl FnOnce(&Path) -> io::Result<ReadRecord>,
        write: impl FnOnce(&Path, Record) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(setting) = approved() else {
            return Ok(());
        };
        let last = self.published();
        let path = storage.join(RECORD);
        if !last.off()
            && setting != BoundarySetting::Off
            && setting != BoundarySetting::Unusable
            && matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            match approved() {
                None => return Ok(()),
                Some(BoundarySetting::On | BoundarySetting::Keep) => {
                    self.publish(Published {
                        flags: KNOWN_ON,
                        ..Published::default()
                    });
                    return Ok(());
                }
                _ => {}
            }
        }

        let lock = open_lock(storage);
        let Some(setting) = approved() else {
            return Ok(());
        };
        let stopped = Published {
            flags: OFF | RETRY_OFF_WRITE,
            ..last
        };
        if setting == BoundarySetting::Off {
            self.publish(stopped);
        }
        let failed_read = |error| {
            if setting != BoundarySetting::Off {
                self.publish(Published {
                    flags: last.flags | READ_FAILED,
                    ..last
                });
            }
            error
        };
        let _lock = lock.map_err(failed_read)?;
        let record = read(&path).map_err(failed_read)?;

        let enabled = match setting {
            BoundarySetting::Off => false,
            BoundarySetting::On => true,
            BoundarySetting::Keep | BoundarySetting::Unusable if last.off() => false,
            BoundarySetting::Keep | BoundarySetting::Unusable => match record {
                ReadRecord::Valid(record) => record.enabled,
                _ => last.enabled() || setting == BoundarySetting::Keep,
            },
        };
        if !enabled {
            self.publish(stopped);
        }
        let process_changed = if enabled {
            last.off()
        } else {
            last.flags & RETRY_OFF_WRITE != 0 || (setting == BoundarySetting::Off && last.enabled())
        };
        let generation = match record {
            ReadRecord::Missing if enabled && !process_changed => HistoryGeneration::default(),
            ReadRecord::Valid(record) if record.enabled == enabled && !process_changed => {
                record.generation
            }
            _ => {
                if matches!(record, ReadRecord::Malformed) {
                    crate::slog_warn!(
                        "Ignoring malformed local history boundary at {}",
                        path.display()
                    );
                }
                if enabled {
                    // A failed enable must not make writes or reads available.
                    self.publish(Published { flags: OFF, ..last });
                }
                let generation = HistoryGeneration::fresh()?;
                write(
                    &path,
                    Record {
                        enabled,
                        generation,
                    },
                )?;
                generation
            }
        };
        self.publish(Published {
            generation,
            flags: if enabled { KNOWN_ON } else { OFF },
        });
        Ok(())
    }
}

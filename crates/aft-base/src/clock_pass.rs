//! Persisted wall-clock checks and process-local health for scheduled maintenance.

use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::pinned_dir::PinnedDir;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY_MS: u64 = 86_400_000;
const JUMP_MS: u64 = 30 * DAY_MS;
/// How long a check counts for the later passes of this process. A pass can run
/// every minute, and each check on the disk saves and flushes a file. Much
/// shorter than a jump, so a jump is still found.
const CHECK_AGAIN_MS: u64 = DAY_MS / 24;
/// How long to wait for another pass that is at its own check, which reads and
/// saves one small file.
const LOCK_WAIT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Pass {
    UndoHistory,
    UndoRows,
    Checkpoints,
    Commands,
    CommandResults,
    CommandRows,
    CommandStores,
    IndexStorage,
    Downloads,
    InspectCaches,
    CallLedger,
    SavedPolicyUses,
    DisplayRecords,
    SandboxEscapeRecords,
    CodemodeOwners,
    ScopeTombstones,
    GithubReadCache,
    WriteLedger,
    StandaloneLogs,
    LspOrphans,
}

impl Pass {
    pub fn name(self) -> &'static str {
        match self {
            Self::UndoHistory => "undo_history",
            Self::UndoRows => "undo_rows",
            Self::Checkpoints => "checkpoints",
            Self::Commands => "commands",
            Self::CommandResults => "command_results",
            Self::CommandRows => "command_rows",
            Self::CommandStores => "command_stores",
            Self::IndexStorage => "index_storage",
            Self::Downloads => "downloads",
            Self::InspectCaches => "inspect_caches",
            Self::CallLedger => "call_ledger",
            Self::SavedPolicyUses => "saved_policy_uses",
            Self::DisplayRecords => "display_records",
            Self::SandboxEscapeRecords => "sandbox_escape_records",
            Self::CodemodeOwners => "codemode_owners",
            Self::ScopeTombstones => "scope_tombstones",
            Self::GithubReadCache => "github_read_cache",
            Self::WriteLedger => "write_ledger",
            Self::StandaloneLogs => "standalone_logs",
            Self::LspOrphans => "lsp_orphans",
        }
    }

    pub fn succeeded(self, now: SystemTime) {
        let timestamp = unix_ms(now).unwrap_or_default();
        LAST_SUCCESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.name(), timestamp);
    }

    pub fn failed(self, error: impl std::fmt::Display) {
        crate::slog_warn!("{} maintenance failed: {error}", self.name());
    }
}

/// Clear an acquired running flag even if the worker panics or cannot start.
#[derive(Debug)]
pub struct ClearRunning<'a>(&'a AtomicBool);

impl<'a> ClearRunning<'a> {
    pub fn acquire(flag: &'a AtomicBool) -> Option<Self> {
        if flag.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(Self(flag))
        }
    }
}

impl Drop for ClearRunning<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

static LAST_SUCCESS: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());

pub fn last_success_unix_ms() -> BTreeMap<&'static str, u64> {
    LAST_SUCCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[derive(Debug)]
pub struct AgePass {
    pub may_delete: bool,
    pub may_retire_unused_indexes: bool,
    pub error: Option<io::Error>,
}

pub fn begin_age_pass(storage: &Path, pass: Pass, now: SystemTime) -> AgePass {
    let mut result = check_age_pass(storage, pass, now).unwrap_or_else(|error| AgePass {
        may_delete: false,
        may_retire_unused_indexes: false,
        error: Some(error),
    });
    if let (false, Some(error)) = (result.may_delete, result.error.as_mut()) {
        *error = io::Error::new(
            error.kind(),
            format!("{error}; age-based deletions were skipped"),
        );
    }
    result
}

/// The time and the index pause that this process last saved for a store.
static CHECKED: Mutex<BTreeMap<(PathBuf, Pass), (u64, u64)>> = Mutex::new(BTreeMap::new());

fn check_age_pass(storage: &Path, pass: Pass, now: SystemTime) -> io::Result<AgePass> {
    let now = unix_ms(now)?;
    let checked = || {
        CHECKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let key = (storage.to_path_buf(), pass);
    if let Some(&(last, pause_until)) = checked().get(&key) {
        if now
            .checked_sub(last)
            .is_some_and(|gap| gap < CHECK_AGAIN_MS)
        {
            return Ok(AgePass {
                may_delete: true,
                may_retire_unused_indexes: now >= pause_until,
                error: None,
            });
        }
    }
    let marker = format!(".aft-{}-clock", pass.name());
    crate::production_storage::refuse_write(&storage.join(&marker))?;
    let lock = format!("{marker}.lock");
    let directory = PinnedDir::open(storage)?;
    let lock = OsStr::new(&lock);
    let lease = match directory.open_file(lock, true) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match directory.open_new_file(lock) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    directory.open_file(lock, true)
                }
                result => result,
            }
        }
        result => result,
    }
    .and_then(|lease| {
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match lease.try_lock().map_err(io::Error::from) {
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result.map(|()| lease),
            }
        }
    });
    if let Err(error) = &lease {
        if error.kind() == io::ErrorKind::WouldBlock {
            // Do not race another pass's decision to accept or reject a jump.
            return Err(io::Error::new(
                error.kind(),
                "another pass is updating the sweep clock",
            ));
        }
    }
    let previous = read_marker(&directory, &marker)?;
    if !directory.same_identity(&PinnedDir::open(storage)?)? {
        return Err(io::Error::other(
            "the maintenance storage folder was replaced",
        ));
    }
    let elapsed = previous.map(|(last, _)| now.checked_sub(last));
    let jump = if matches!(elapsed, Some(None)) {
        Some("the clock moved backwards")
    } else if elapsed.flatten().is_some_and(|gap| gap > JUMP_MS) {
        Some("the previous pass was more than 30 days ago")
    } else {
        None
    };
    let pause_until = if pass != Pass::IndexStorage {
        0
    } else if elapsed.flatten().is_none_or(|gap| gap > DAY_MS) {
        now.saturating_add(DAY_MS)
    } else {
        previous.map_or(0, |(_, pause)| pause)
    };
    let error = lease
        .and_then(|_lease| {
            atomic_write(
                &storage.join(&marker),
                format!("{now} {pause_until}\n").as_bytes(),
                AtomicWriteDurability::FileAndDirectory,
            )
        })
        .err();
    if let (Some(reason), None) = (jump, &error) {
        crate::slog_warn!(
            "{} maintenance skipped age-based deletions because {reason}",
            pass.name()
        );
    }
    if error.is_none() {
        checked().insert(key, (now, pause_until));
    }
    // Missing or malformed content gives no evidence of a jump. A full disk
    // that prevents saving the next time does not stop ordinary cleanup.
    let may_delete = jump.is_none();
    Ok(AgePass {
        may_delete,
        may_retire_unused_indexes: may_delete && now >= pause_until,
        error,
    })
}

fn read_marker(directory: &PinnedDir, name: &str) -> io::Result<Option<(u64, u64)>> {
    let file = match directory.open_file(OsStr::new(name), false) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let mut bytes = Vec::new();
    file.take(64).read_to_end(&mut bytes)?;
    Ok(parse_marker(&bytes))
}

fn parse_marker(bytes: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
    let (last, pause) = text.split_once(' ')?;
    Some((last.parse().ok()?, pause.parse().ok()?))
}

fn unix_ms(now: SystemTime) -> io::Result<u64> {
    let elapsed = now.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    u64::try_from(elapsed.as_millis()).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(days: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(days * 86_400)
    }

    #[test]
    fn clock_pass_skips_forward_and_backward_jumps_only_once_per_store_and_pass() {
        let storage = tempfile::tempdir().unwrap();
        let check = |pass, day| begin_age_pass(storage.path(), pass, at(day));
        for pass in [
            Pass::UndoHistory,
            Pass::Checkpoints,
            Pass::Commands,
            Pass::CommandRows,
            Pass::IndexStorage,
        ] {
            assert!(check(pass, 180).may_delete);
        }
        for pass in [
            Pass::UndoHistory,
            Pass::Checkpoints,
            Pass::Commands,
            Pass::CommandRows,
            Pass::IndexStorage,
        ] {
            assert!(check(pass, 210).may_delete, "30 days is not a jump");
            assert!(!check(pass, 241).may_delete);
            assert!(check(pass, 241).may_delete);
            assert!(!check(pass, 240).may_delete);
            assert!(check(pass, 240).may_delete);
        }
    }

    #[test]
    fn clock_pass_saves_once_an_hour_and_still_finds_a_jump() {
        let storage = tempfile::tempdir().unwrap();
        let check = |seconds| {
            let now = at(180) + Duration::from_secs(seconds);
            begin_age_pass(storage.path(), Pass::Commands, now)
        };
        let saved = || {
            let marker = storage.path().join(".aft-commands-clock");
            parse_marker(&std::fs::read(marker).unwrap()).unwrap().0 - 180 * DAY_MS
        };
        assert!(check(0).may_delete);
        assert!(check(3_599).may_delete);
        assert_eq!(saved(), 0);
        assert!(check(3_600).may_delete);
        assert_eq!(saved(), 3_600_000);
        assert!(!check(3_599).may_delete, "backwards");
        assert!(check(3_600).may_delete);
        assert!(!check(31 * 86_400 + 3_600).may_delete, "forward");
    }

    #[test]
    fn clock_pass_replaces_malformed_marker_but_refuses_unreadable_marker() {
        let storage = tempfile::tempdir().unwrap();
        let marker = storage.path().join(".aft-commands-clock");
        std::fs::write(&marker, "malformed").unwrap();
        let repaired = begin_age_pass(storage.path(), Pass::Commands, at(180));
        assert!(repaired.may_delete && repaired.error.is_none());
        assert_eq!(
            parse_marker(&std::fs::read(&marker).unwrap()),
            Some((180 * DAY_MS, 0))
        );
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let unreadable = begin_age_pass(storage.path(), Pass::Commands, at(181));
        assert!(!unreadable.may_delete && unreadable.error.is_some());
    }

    #[test]
    fn clock_pass_save_failure_blocks_only_when_the_previous_time_is_not_safe() {
        let storage = tempfile::tempdir().unwrap();
        let check = |day| begin_age_pass(storage.path(), Pass::Commands, at(day));
        assert!(check(180).may_delete);
        let fail_save = || {
            crate::durability::BEFORE_TEMP_CREATE.with(|slot| {
                slot.replace(Some(Box::new(|temporary| {
                    std::fs::create_dir(temporary).unwrap()
                })));
            })
        };
        fail_save();
        let ordinary = check(181);
        assert!(ordinary.may_delete && ordinary.error.is_some());
        fail_save();
        let jump = check(240);
        assert!(!jump.may_delete && jump.error.is_some());
        assert!(
            !check(240).may_delete,
            "the failed save did not consume the skip"
        );
        assert!(check(240).may_delete);
        std::fs::remove_file(storage.path().join(".aft-commands-clock")).unwrap();
        fail_save();
        let missing = check(241);
        assert!(missing.may_delete && missing.error.is_some());
    }

    #[test]
    fn clock_pass_running_flag_reopens_after_unwind() {
        let flag = AtomicBool::new(false);
        let outcome = std::panic::catch_unwind(|| {
            let _running = ClearRunning::acquire(&flag).unwrap();
            assert!(ClearRunning::acquire(&flag).is_none());
            panic!("the worker stopped unexpectedly");
        });
        assert!(outcome.is_err());
        assert!(ClearRunning::acquire(&flag).is_some());
    }
}

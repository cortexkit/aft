use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_DIRECTORIES: usize = 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;
// Some filesystems give several consecutive directory writes the same timestamp.
// Do not memoize a scan begun in the same timestamp window as the last write.
pub(super) const DIRECTORY_SETTLE_TIME: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DirectoryStamp {
    identity: (u64, u64),
    modified: SystemTime,
    changed: SystemTime,
}

impl DirectoryStamp {
    #[cfg(unix)]
    pub(super) fn read(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.is_dir() {
            return None;
        }
        Some(Self {
            identity: (metadata.dev(), metadata.ino()),
            modified: metadata.modified().ok()?,
            changed: Self::from_epoch(Duration::new(
                metadata.ctime().try_into().ok()?,
                metadata.ctime_nsec().try_into().ok()?,
            ))?,
        })
    }

    #[cfg(windows)]
    pub(super) fn read(path: &Path) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
        };

        let dir = crate::pinned_dir::PinnedDir::open(path).ok()?;
        let mut info = FILE_BASIC_INFO::default();
        // The handle and output buffer remain valid for the duration of the call.
        if unsafe {
            GetFileInformationByHandleEx(
                dir.file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return None;
        }
        fn filetime(ticks: i64) -> Option<SystemTime> {
            // FILETIME counts 100 ns ticks since 1601, not the Unix epoch.
            let ticks: u64 = ticks
                .checked_sub(116_444_736_000_000_000)?
                .try_into()
                .ok()?;
            DirectoryStamp::from_epoch(Duration::new(
                ticks / 10_000_000,
                ((ticks % 10_000_000) * 100) as u32,
            ))
        }
        Some(Self {
            identity: dir.directory_identity().ok()?,
            modified: filetime(info.LastWriteTime)?,
            changed: filetime(info.ChangeTime)?,
        })
    }

    fn from_epoch(duration: Duration) -> Option<SystemTime> {
        SystemTime::UNIX_EPOCH.checked_add(duration)
    }

    pub(super) fn is_settled(self) -> bool {
        self.changed
            .elapsed()
            .is_ok_and(|age| age >= DIRECTORY_SETTLE_TIME)
    }
}

/// The state of the task rows at one moment. Two equal values mean that no
/// task row was written or deleted between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowStamp {
    database: usize,
    /// This process's writes to task rows, on any connection.
    revision: u64,
    /// Commits by other connections, which only SQLite can count.
    version: i64,
}

impl RowStamp {
    /// Call with the database lock held, so no write of this process falls
    /// between the stamp and the query it belongs to.
    pub(super) fn read(
        pool: &crate::db::DbMutex,
        conn: &rusqlite::Connection,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            database: std::ptr::from_ref(pool) as usize,
            revision: crate::db::bash_tasks::store_revision(),
            version: conn.query_row("PRAGMA data_version", [], |row| row.get(0))?,
        })
    }
}

pub(super) struct CompletedScan {
    stamp: DirectoryStamp,
    /// The task rows as they were when every name below was last found in them.
    pub(super) rows: RowStamp,
    pub(super) task_ids: Box<[String]>,
    bytes: usize,
}

/// A scan can be reused across projects because it indexes all valid bundles in
/// a session directory, not just bundles for the project that triggered it.
#[derive(Default)]
pub(super) struct ReplayMemo {
    scans: HashMap<PathBuf, CompletedScan>,
    insertion_order: VecDeque<PathBuf>,
    bytes: usize,
}

impl ReplayMemo {
    pub(super) fn lookup(
        &mut self,
        dir: &Path,
        stamp: DirectoryStamp,
    ) -> Option<&mut CompletedScan> {
        self.scans.get_mut(dir).filter(|scan| scan.stamp == stamp)
    }

    pub(super) fn remember(
        &mut self,
        dir: PathBuf,
        stamp: DirectoryStamp,
        rows: RowStamp,
        ids: HashSet<String>,
    ) {
        let bytes = ids
            .iter()
            .map(|id| std::mem::size_of::<String>() + id.capacity())
            .sum::<usize>()
            // The map and its FIFO each own a path.
            + 2 * (std::mem::size_of::<PathBuf>() + dir.capacity())
            + std::mem::size_of::<CompletedScan>();
        if bytes > MAX_BYTES {
            return;
        }
        if let Some(old) = self.scans.remove(&dir) {
            self.bytes -= old.bytes;
            self.insertion_order.retain(|path| path != &dir);
        }
        while self.scans.len() >= MAX_DIRECTORIES || self.bytes + bytes > MAX_BYTES {
            let oldest = self.insertion_order.pop_front().expect("memo has entries");
            self.bytes -= self.scans.remove(&oldest).expect("memo entry exists").bytes;
        }
        self.insertion_order.push_back(dir.clone());
        self.scans.insert(
            dir,
            CompletedScan {
                stamp,
                rows,
                task_ids: ids.into_iter().collect(),
                bytes,
            },
        );
        self.bytes += bytes;
    }

    pub(super) fn memory(&self) -> (usize, u64) {
        (self.scans.len(), self.bytes as u64)
    }
}

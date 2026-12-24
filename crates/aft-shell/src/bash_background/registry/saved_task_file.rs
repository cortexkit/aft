//! What the saved task scan learned, kept in one file per storage root so that
//! the next AFT process doesn't read every saved record again.
//!
//! The file only spares reading: whatever it doesn't mention is read as if it
//! didn't exist. A file that isn't exactly what this build writes is therefore
//! ignored as a whole, never used in part.
//!
//! Integers are little-endian. After [`MAGIC`] (which contains the format's
//! version) and the number of session folders comes each folder: its harness
//! folder's and its own name, its modification time, the ids of its finished
//! tasks, its unfinished tasks with their scope and its remaining tasks. The
//! last 32 bytes are the BLAKE3 hash of everything before them.

use super::task_records::ScopeKey;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "saved-task-scan.bin";
/// Change the number at its end whenever the format or its meaning changes.
const MAGIC: &[u8; 16] = b"AFT task scan 01";
const HASH_LEN: usize = blake3::OUT_LEN;
/// Room for about four million tasks.
const MAX_LEN: u64 = 32 * 1024 * 1024;

/// One session folder as the file describes it.
#[derive(Debug, Default, PartialEq)]
pub(super) struct SavedFolder {
    /// The harness folder that holds the session, or nothing for a session
    /// directly below the storage root.
    pub(super) harness: String,
    pub(super) session: String,
    /// See `SessionFolder::listed`.
    pub(super) listed: Option<SystemTime>,
    /// Tasks whose record was read as finished, by numeric id.
    pub(super) finished: Vec<u64>,
    pub(super) unfinished: Vec<(String, ScopeKey)>,
    /// Every other known task. The next process must look at them.
    pub(super) open: Vec<String>,
}

impl SavedFolder {
    /// Split a session folder's path into the names that the file stores.
    /// Without an answer the folder is left out, so it's read again.
    pub(super) fn at(storage_root: &Path, path: &Path) -> Option<Self> {
        let mut names = path
            .strip_prefix(storage_root)
            .ok()?
            .iter()
            .map(|name| name.to_str());
        let first = names.next()??;
        let harness = if first == "bash-tasks" {
            ""
        } else if names.next()?? == "bash-tasks" {
            first
        } else {
            return None;
        };
        let session = names.next()??;
        names.next().is_none().then(|| Self {
            harness: harness.to_owned(),
            session: session.to_owned(),
            ..Self::default()
        })
    }

    pub(super) fn path(&self, storage_root: &Path) -> PathBuf {
        let mut path = storage_root.to_path_buf();
        if !self.harness.is_empty() {
            path.push(&self.harness);
        }
        path.push("bash-tasks");
        path.push(&self.session);
        path
    }
}

/// The saved folders of `storage_root`, or nothing if there is no file or it
/// can't be trusted. A warning says why.
pub(super) fn read(storage_root: &Path) -> Vec<SavedFolder> {
    let path = storage_root.join(FILE_NAME);
    match read_bytes(&path).and_then(|bytes| decode(&bytes).ok_or_else(|| odd("damaged"))) {
        Ok(folders) => folders,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                crate::slog_warn!(
                    "saved task scan: {} is not used, so every record is read: {error}",
                    path.display()
                );
            }
            Vec::new()
        }
    }
}

/// Replace the file. A crash can leave the old file or a damaged one, because
/// nothing here waits for the disk; the hash tells them apart.
pub(super) fn write(storage_root: &Path, folders: &[SavedFolder]) -> io::Result<()> {
    let bytes = encode(folders);
    if bytes.len() as u64 > MAX_LEN {
        return Err(odd("too large"));
    }
    let path = storage_root.join(FILE_NAME);
    crate::production_storage::refuse_write(&path)?;
    aft_base::durability::atomic_write(
        &path,
        &bytes,
        aft_base::durability::AtomicWriteDurability::None,
    )
}

fn odd(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(odd("not a regular file"));
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(odd("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(odd("other users can change it"));
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_LEN + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LEN {
        return Err(odd("too large"));
    }
    Ok(bytes)
}

fn encode(folders: &[SavedFolder]) -> Vec<u8> {
    fn number(bytes: &mut Vec<u8>, value: usize) {
        bytes.extend((value as u32).to_le_bytes());
    }
    fn text(bytes: &mut Vec<u8>, value: &str) {
        number(bytes, value.len());
        bytes.extend(value.as_bytes());
    }
    let ids: usize = folders.iter().map(|folder| folder.finished.len()).sum();
    let mut bytes = Vec::with_capacity(ids * 8 + folders.len() * 64 + 1024);
    bytes.extend(MAGIC);
    number(&mut bytes, folders.len());
    for folder in folders {
        text(&mut bytes, &folder.harness);
        text(&mut bytes, &folder.session);
        match folder.listed {
            None => bytes.push(0),
            Some(at) => {
                let (kind, distance) = match at.duration_since(UNIX_EPOCH) {
                    Ok(after) => (1, after),
                    Err(before) => (2, before.duration()),
                };
                bytes.push(kind);
                bytes.extend(distance.as_secs().to_le_bytes());
                bytes.extend(distance.subsec_nanos().to_le_bytes());
            }
        }
        number(&mut bytes, folder.finished.len());
        for id in &folder.finished {
            bytes.extend(id.to_le_bytes());
        }
        number(&mut bytes, folder.unfinished.len());
        for (task_id, scope) in &folder.unfinished {
            text(&mut bytes, task_id);
            text(&mut bytes, &scope.owner);
            text(&mut bytes, &scope.scope_ref);
            bytes.extend(scope.epoch.to_le_bytes());
        }
        number(&mut bytes, folder.open.len());
        for task_id in &folder.open {
            text(&mut bytes, task_id);
        }
    }
    let hash = blake3::hash(&bytes);
    bytes.extend(hash.as_bytes());
    bytes
}

fn decode(bytes: &[u8]) -> Option<Vec<SavedFolder>> {
    let (content, hash) = bytes.split_at_checked(bytes.len().checked_sub(HASH_LEN)?)?;
    if blake3::hash(content).as_bytes() != hash {
        return None;
    }
    let mut input = Input(content.strip_prefix(MAGIC)?);
    let folders = input.list(Input::folder)?;
    input.0.is_empty().then_some(folders)
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn text(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        Some(std::str::from_utf8(self.bytes(len)?).ok()?.to_owned())
    }

    /// One name inside a folder, never a path that leads out of it.
    fn name(&mut self) -> Option<String> {
        let name = self.text()?;
        let mut parts = Path::new(&name).components();
        let single = matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(part)), None) if part == name.as_str()
        );
        single.then_some(name)
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        // Grown as the items arrive: the count alone reserves nothing.
        (0..self.u32()?).map(|_| item(self)).collect()
    }

    fn folder(&mut self) -> Option<SavedFolder> {
        Some(SavedFolder {
            harness: match self.0.get(..4)? {
                [0, 0, 0, 0] => self.text()?,
                _ => self.name()?,
            },
            session: self.name()?,
            listed: match self.bytes(1)? {
                [0] => None,
                [kind @ (1 | 2)] => {
                    let (secs, nanos) = (self.u64()?, self.u32()?);
                    let distance = (nanos < 1_000_000_000).then(|| Duration::new(secs, nanos))?;
                    Some(if *kind == 1 {
                        UNIX_EPOCH.checked_add(distance)?
                    } else {
                        UNIX_EPOCH.checked_sub(distance)?
                    })
                }
                _ => return None,
            },
            finished: self.list(Self::u64)?,
            unfinished: self.list(|input| {
                Some((
                    input.name()?,
                    ScopeKey {
                        owner: input.text()?,
                        scope_ref: input.text()?,
                        epoch: input.u64()?,
                    },
                ))
            })?,
            open: self.list(Self::name)?,
        })
    }
}

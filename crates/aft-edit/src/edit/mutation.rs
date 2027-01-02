//! In-process compare-and-write admission shared by every source mutation.

use crate::error::AftError;
use crate::file_identity::FileIdentity;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let metadata = std::fs::metadata(path)?;
    if metadata.is_dir() {
        // Preserve the OS error that reading a directory returned before the
        // regular-file check, without opening a path that could now be a FIFO.
        #[cfg(unix)]
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
        #[cfg(windows)]
        return Err(std::io::Error::from_raw_os_error(
            windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32,
        ));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    // The name can be replaced after the metadata check; use a nonblocking
    // open and check the opened handle before consuming any bytes.
    crate::bounded_io::open_observed_content_file(path)
}

#[doc(hidden)]
pub fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[doc(hidden)]
pub fn read_regular_text(path: &Path) -> std::io::Result<String> {
    std::io::read_to_string(open_regular(path)?)
}

fn same_regular_bytes(path: &Path, expected: &[u8]) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = open_regular(path)?;
    let mut block = [0; 16 * 1024];
    for wanted in expected.chunks(block.len()) {
        let current = &mut block[..wanted.len()];
        file.read_exact(current)?;
        if current != wanted {
            return Ok(false);
        }
    }
    Ok(file.read(&mut block[..1])? == 0)
}
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Path(PathBuf),
    File(FileIdentity),
    Entry(FileIdentity, std::ffi::OsString),
}

static HELD: LazyLock<(Mutex<HashMap<Key, usize>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

/// Owns admission, not a mutex guard: no registry mutex is held during I/O.
#[doc(hidden)]
pub struct FileLock(Vec<Key>);

impl Drop for FileLock {
    fn drop(&mut self) {
        let (held, wake) = &*HELD;
        let mut held = held.lock();
        for key in &self.0 {
            let count = held.get_mut(key).expect("file admission is held");
            *count -= 1;
            if *count == 0 {
                held.remove(key);
            }
        }
        wake.notify_all();
    }
}

fn resolved(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) {
        return resolved(parent).join(leaf);
    }
    crate::path_identity::lexical_normalize(path)
}

/// Admit a sorted set in one registry turn, never holding one file while
/// waiting for another. Native identities also serialize hard-link aliases;
/// resolved names remain stable when an atomic rename changes the inode.
/// Parent identities protect new names reached through directory aliases too.
#[doc(hidden)]
pub fn lock_files(paths: &[&Path]) -> Vec<FileLock> {
    let mut entries: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| (resolved(path), *path, index))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let keys: Vec<Vec<Key>> = entries
        .iter()
        .map(|(name, path, _)| {
            let mut keys = vec![Key::Path(name.clone())];
            if let (Some(parent), Some(leaf)) = (name.parent(), name.file_name()) {
                if let Ok((_, identity)) = crate::file_identity::metadata(parent) {
                    if identity != FileIdentity::Unavailable {
                        #[cfg(windows)]
                        let leaf = std::ffi::OsString::from(leaf.to_string_lossy().to_lowercase());
                        #[cfg(not(windows))]
                        let leaf = leaf.to_os_string();
                        keys.push(Key::Entry(identity, leaf));
                    }
                }
            }
            if let Ok((_, identity)) = crate::file_identity::metadata(path) {
                if identity != FileIdentity::Unavailable {
                    keys.push(Key::File(identity));
                }
            }
            keys
        })
        .collect();
    let (held, wake) = &*HELD;
    let mut held = held.lock();
    while keys.iter().flatten().any(|key| held.contains_key(key)) {
        wake.wait(&mut held);
    }
    for key in keys.iter().flatten() {
        *held.entry(key.clone()).or_default() += 1;
    }
    let mut locks: Vec<_> = entries
        .into_iter()
        .zip(keys)
        .map(|((_, _, index), keys)| (index, FileLock(keys)))
        .collect();
    locks.sort_by_key(|(index, _)| *index);
    locks.into_iter().map(|(_, guard)| guard).collect()
}

/// Strong stat evidence on Unix; identity, time and bytes on other platforms.
/// The bytes fallback also covers symlinks and filesystems without identities.
#[derive(Clone, PartialEq)]
#[doc(hidden)]
pub struct Version {
    exists: bool,
    resolved: PathBuf,
    stat: Option<crate::backup::DiskFileVersion>,
    identity: Option<FileIdentity>,
    modified: Option<std::time::SystemTime>,
    len: Option<u64>,
    bytes: Option<std::sync::Arc<[u8]>>,
}

impl Version {
    #[doc(hidden)]
    pub fn exists(&self) -> bool {
        self.exists
    }

    #[doc(hidden)]
    pub fn read(path: &Path) -> Self {
        let mut version = Self::existing(path, std::sync::Arc::from([]));
        match read_regular(path) {
            Ok(bytes) => {
                version.bytes = Some(bytes.into());
                version
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::missing(path),
            // Preserve the tool's ordinary per-file I/O failure handling. Stat
            // evidence still protects unreadable paths and directories.
            Err(_) => {
                version.bytes = None;
                version
            }
        }
    }

    #[doc(hidden)]
    pub fn set_bytes(&mut self, bytes: std::sync::Arc<[u8]>) {
        self.bytes = Some(bytes);
    }

    #[doc(hidden)]
    pub fn existing(path: &Path, bytes: std::sync::Arc<[u8]>) -> Self {
        let metadata = crate::file_identity::metadata(path).ok();
        Self {
            exists: true,
            resolved: resolved(path),
            stat: crate::backup::DiskFileVersion::of_path(path),
            identity: metadata.as_ref().map(|(_, identity)| *identity),
            modified: metadata
                .as_ref()
                .and_then(|(metadata, _)| metadata.modified().ok()),
            len: metadata.map(|(metadata, _)| metadata.len()),
            bytes: Some(bytes),
        }
    }

    /// The version of the file at `path` without its content, for a file that
    /// can be too large to keep in memory.
    #[doc(hidden)]
    pub fn without_content(path: &Path) -> Self {
        Self {
            bytes: None,
            ..Self::existing(path, std::sync::Arc::from([]))
        }
    }

    pub(super) fn confirm_opened_identity(
        &self,
        path: &Path,
        opened: crate::file_identity::FileIdentity,
    ) -> Result<(), AftError> {
        if self.identity == Some(opened) {
            Ok(())
        } else {
            Err(AftError::FileChangedSinceRead {
                path: path.display().to_string(),
            })
        }
    }

    #[doc(hidden)]
    pub fn missing(path: &Path) -> Self {
        Self {
            exists: false,
            resolved: resolved(path),
            stat: None,
            identity: None,
            modified: None,
            len: None,
            bytes: None,
        }
    }

    #[doc(hidden)]
    pub fn check(&self, path: &Path) -> Result<(), AftError> {
        self.compare(path, true, false)
    }

    /// Compare the exact bytes that an editor used to prepare a replacement.
    #[doc(hidden)]
    pub fn check_exact_bytes(&self, path: &Path) -> Result<(), AftError> {
        self.compare(path, true, true)?;
        self.check_without_reading(path)
    }

    /// Check the bytes bound to this version. The writer must still compare
    /// the version at the point of mutation, since another program can save it.
    #[doc(hidden)]
    pub fn require_text(&self, path: &Path) -> Result<(), AftError> {
        if !self.exists {
            return Ok(());
        }
        if let Some(bytes) = &self.bytes {
            return super::text_target::require_text(path, bytes);
        }
        let bytes = read_regular(path).map_err(|error| AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        })?;
        super::text_target::require_text(path, &bytes)
    }

    /// Like [`Self::check`], but compares only the size, the times and the file's
    /// identity. It runs right before the file is replaced, where reading a large
    /// file would give someone else time to save it.
    pub(crate) fn check_without_reading(&self, path: &Path) -> Result<(), AftError> {
        self.compare(path, false, false)
    }

    fn compare(&self, path: &Path, may_read: bool, exact: bool) -> Result<(), AftError> {
        let same = if self.exists {
            let metadata = crate::file_identity::metadata(path).ok();
            let info = metadata.as_ref().map(|(info, _)| info);
            self.resolved == resolved(path)
                && self.stat == crate::backup::DiskFileVersion::of_path(path)
                && self.identity == metadata.as_ref().map(|(_, identity)| *identity)
                && self.modified == info.and_then(|info| info.modified().ok())
                && self.len == info.map(|info| info.len())
                && ((self.stat.is_some() && !exact)
                    || !may_read
                    || self.bytes.as_ref().is_none_or(|bytes| {
                        if exact {
                            same_regular_bytes(path, bytes).unwrap_or(false)
                        } else {
                            read_regular(path)
                                .is_ok_and(|current| current.as_slice() == bytes.as_ref())
                        }
                    }))
        } else {
            std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        if same {
            Ok(())
        } else {
            Err(changed_since_read(path))
        }
    }
}

/// A restore changes the entry itself, not the file a final symlink leads to.
/// Keep the link spelling as well as the usual compare-and-write evidence.
#[derive(Clone)]
pub enum RestoreVersion {
    Entry(Version, Option<blake3::Hash>),
    Link(PathBuf),
}

impl RestoreVersion {
    pub fn check(&self, path: &Path) -> Result<(), AftError> {
        match self {
            Self::Entry(version, digest) => {
                if std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_symlink()) {
                    return Err(changed_since_read(path));
                }
                version.check_without_reading(path)?;
                if let Some(expected) = digest {
                    let mut hasher = blake3::Hasher::new();
                    if open_regular(path)
                        .and_then(|file| hasher.update_reader(file).map(|_| ()))
                        .is_err()
                        || hasher.finalize() != *expected
                    {
                        return Err(changed_since_read(path));
                    }
                    version.check_without_reading(path)?;
                }
                Ok(())
            }
            Self::Link(target)
                if std::fs::read_link(path)
                    .as_ref()
                    .is_ok_and(|now| now == target) =>
            {
                Ok(())
            }
            Self::Link(_) => Err(changed_since_read(path)),
        }
    }
}

#[doc(hidden)]
pub fn changed_since_read(path: &Path) -> AftError {
    AftError::FileChangedSinceRead {
        path: path.display().to_string(),
    }
}

#[cfg(any(test, feature = "test-support"))]
type BeforeCheck = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(any(test, feature = "test-support"))]
type Hooks = LazyLock<Mutex<HashMap<PathBuf, BeforeCheck>>>;
#[cfg(any(test, feature = "test-support"))]
static BEFORE_CHECK: Hooks = LazyLock::new(|| Mutex::new(HashMap::new()));
#[cfg(any(test, feature = "test-support"))]
static BEFORE_LAST_LOOK: Hooks = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Hooks are keyed by the resolved path, so a hook set for a test's path
/// fires however a tool spells it (on Windows, `apply_patch` and the test can
/// differ by the `\\?\` prefix).
#[cfg(any(test, feature = "test-support"))]
pub fn set_before_check(path: &Path, hook: Option<BeforeCheck>) {
    set_hook(&BEFORE_CHECK, path, hook);
}

/// Like [`set_before_check`], for the look right before a single file is
/// replaced, when the new content already waits in a temporary file.
#[cfg(any(test, feature = "test-support"))]
pub fn set_before_last_look(path: &Path, hook: Option<BeforeCheck>) {
    set_hook(&BEFORE_LAST_LOOK, path, hook);
}

#[cfg(any(test, feature = "test-support"))]
fn set_hook(hooks: &Hooks, path: &Path, hook: Option<BeforeCheck>) {
    let mut hooks = hooks.lock();
    if let Some(hook) = hook {
        hooks.insert(resolved(path), hook);
    } else {
        hooks.remove(&resolved(path));
    }
}

#[doc(hidden)]
pub fn before_check(path: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    run_hook(&BEFORE_CHECK, path);
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = path;
}

pub(crate) fn before_last_look(path: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    run_hook(&BEFORE_LAST_LOOK, path);
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = path;
}

#[cfg(any(test, feature = "test-support"))]
fn run_hook(hooks: &Hooks, path: &Path) {
    let hook = hooks.lock().get(&resolved(path)).cloned();
    if let Some(hook) = hook {
        hook();
    }
}

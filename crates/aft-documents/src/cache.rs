use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aft_base::atomic_replace::{atomic_replace_with_hooks, NoReplaceHooks, ReplaceSync};
use aft_base::cache_location::{pin_cache_child_directory, refuse_durable_cache_write};
use aft_base::pinned_dir::PinnedDir;
use aft_base::private_storage;
use aft_store::ContentKey;
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};

use crate::{process::MAX_ANSWER_BYTES, DocumentError, DocumentText, Format};

pub(crate) type Cached = Result<Arc<DocumentText>, DocumentError>;
const MAX_CACHE_BYTES: u64 = 2 << 30;
const TRIM_INTERVAL_BYTES: u64 = 128 << 20;
const TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const READER_ENDED_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Compressed bytes written since this process last tried to trim each root.
#[derive(Default)]
pub(crate) struct Writes(HashMap<PathBuf, u64>);

impl Writes {
    fn should_trim(&mut self, root: &Path, written: u64) -> bool {
        if let Some(total) = self.0.get_mut(root) {
            *total = total.saturating_add(written);
            if *total < TRIM_INTERVAL_BYTES {
                return false;
            }
            *total = 0;
        } else {
            self.0.insert(root.to_owned(), 0);
        }
        true
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Key {
    root: PathBuf,
    pub(crate) format: Format,
    pub(crate) content: ContentKey,
}

impl Key {
    pub(crate) fn new(root: &Path, format: Format, content: ContentKey) -> Self {
        Self {
            root: root.join("documents"),
            format,
            content,
        }
    }

    fn location(&self) -> (String, String) {
        let hash = self.content.to_string();
        let format = match self.format {
            Format::Word => "word",
            Format::Excel => "excel",
            Format::OldExcel => "xls",
            Format::OpenSheet => "ods",
            Format::PowerPoint => "powerpoint",
            Format::Epub => "epub",
            Format::Email => "email",
            Format::Mailbox => "mailbox",
            Format::Pdf => "pdf",
        };
        (
            hash[..2].to_owned(),
            format!("{hash}-{format}-{}", self.format.version()),
        )
    }

    pub(crate) fn get(&self) -> Option<Cached> {
        let (shard, name) = self.location();
        let dir = pin_cache_child_directory(&self.root.join(shard)).ok()?;
        let name = OsStr::new(&name);
        let file = dir.open_file(name, false).ok()?;
        let metadata = file.metadata().ok()?;
        if metadata.len() > MAX_CACHE_BYTES {
            return None;
        }
        // Check the gzip trailer, including its checksum, by reading through
        // EOF. A length limit above JSON decoding also bounds a corrupt cache.
        let gz = MultiGzDecoder::new(file).take(MAX_ANSWER_BYTES as u64 + 1);
        let mut input = BufReader::new(gz);
        let result: Result<DocumentText, DocumentError> =
            serde_json::from_reader(&mut input).ok()?;
        if input.get_ref().limit() == 0
            || result.as_ref().is_ok_and(|text| text.format != self.format)
            || !is_cacheable(&result)
        {
            return None;
        }
        let modified = metadata.modified().ok();
        if matches!(result, Err(DocumentError::ReaderEnded { .. })) {
            // A timeout may be caused by load rather than by these bytes.
            // Leave this clock at the write time so repeated reads can't
            // postpone the next attempt.
            if modified?.elapsed().unwrap_or_default() >= READER_ENDED_TTL {
                return None;
            }
        } else {
            mark_recent(&dir, name, modified);
        }
        Some(result.map(Arc::new))
    }

    pub(crate) fn put(&self, result: &Cached, writes: &mut Writes) {
        if is_cacheable(result) {
            // A missing or unwritable cache must not lose the answer in hand.
            let _ = self.write(result, MAX_CACHE_BYTES, writes);
        }
    }

    fn write(&self, result: &Cached, budget: u64, writes: &mut Writes) -> io::Result<()> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        serde_json::to_writer(&mut gz, &result.as_ref().map(Arc::as_ref))?;
        let bytes = gz.finish()?;
        if bytes.len() as u64 > budget {
            return Ok(());
        }

        let (shard, name) = self.location();
        let path = self.root.join(&shard);
        refuse_durable_cache_write(&path)?;
        private_storage::create_dir_all(&path)?;
        let root = pin_cache_child_directory(&self.root)?;
        let lock_name = OsStr::new("write.lock");
        let lock = match root.open_new_file(lock_name) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                root.open_file(lock_name, true)?
            }
            file => file?,
        };
        // Serialize publication with trimming in other AFT processes. Readers
        // don't need this lock: rename publishes whole files.
        lock.lock()?;
        let dir = root.open_dir_at(OsStr::new(&shard))?;
        atomic_replace_with_hooks(
            &dir,
            OsStr::new(&name),
            &bytes,
            ReplaceSync::None,
            &mut NoReplaceHooks,
        )?;
        // A little overshoot is cheaper than scanning the entire cache after
        // every document, especially when small results arrive together.
        if writes.should_trim(&self.root, bytes.len() as u64) {
            trim(&root, budget)?;
        }
        Ok(())
    }
}

fn is_cacheable<T>(result: &Result<T, DocumentError>) -> bool {
    !matches!(result, Err(DocumentError::NotSupported))
}

fn mark_recent(dir: &PinnedDir, name: &OsStr, modified: Option<SystemTime>) {
    let now = SystemTime::now();
    if modified
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= TOUCH_INTERVAL)
    {
        if let Ok(file) = dir.open_file(name, true) {
            // A writer may have replaced what we read, possibly with an
            // error whose time must not be changed.
            if file.metadata().and_then(|m| m.modified()).ok() == modified {
                let _ = file.set_modified(now);
            }
        }
    }
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_entry(name: &str, shard: &str) -> bool {
    let Some((hash, rest)) = name.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash.starts_with(shard)
        && is_hex(hash)
        && rest
            .rsplit_once('-')
            .is_some_and(|(_, version)| version.parse::<u32>().is_ok())
}

fn trim(root: &PinnedDir, budget: u64) -> io::Result<()> {
    crate::list_storage::remove_missing_roots(root);
    let mut total = 0u64;
    let mut entries = Vec::new();
    for shard in root.list_names()? {
        let Some(shard_name) = shard.to_str().filter(|s| s.len() == 2 && is_hex(s)) else {
            continue;
        };
        let Ok(dir) = root.open_dir_at(&shard) else {
            continue;
        };
        scan_shard(&dir, shard_name, |name, size, used| {
            total = total.saturating_add(size);
            entries.push((used, shard.clone(), name, size));
        })?;
    }
    if total > budget {
        entries.sort_unstable();
        for (_, shard, name, size) in entries {
            root.open_dir_at(&shard)?.remove_file(&name)?;
            total -= size;
            if total <= budget {
                break;
            }
        }
    }
    Ok(())
}

fn is_trim_candidate(dir: &PinnedDir, shard: &str, name: &OsStr) -> bool {
    let Some(spelling) = name.to_str() else {
        return false;
    };
    if spelling.starts_with(".aft-tmp-") {
        // The lock excludes writers, so only a stopped writer can have left
        // a staging file here.
        let _ = dir.remove_file(name);
    }
    is_entry(spelling, shard)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn scan_shard(
    dir: &PinnedDir,
    shard: &str,
    mut record: impl FnMut(OsString, u64, SystemTime),
) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    for entry in dir.unix_entries()? {
        let (name, _) = entry?;
        if !is_trim_candidate(dir, shard, &name) {
            continue;
        }
        let c_name = CString::new(name.as_bytes())?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe {
            libc::fstatat(
                dir.file.as_raw_fd(),
                c_name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                continue;
            }
            return Err(error);
        }
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT == libc::S_IFREG {
            let modified = SystemTime::UNIX_EPOCH
                .checked_add(Duration::new(
                    stat.st_mtime.max(0) as u64,
                    stat.st_mtime_nsec as u32,
                ))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            record(name, stat.st_size.max(0) as u64, modified);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn scan_shard(
    dir: &PinnedDir,
    shard: &str,
    mut record: impl FnMut(OsString, u64, SystemTime),
) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    // Like PinnedDir::list_names, verify the path around enumeration. Windows
    // DirEntry supplies metadata from the listing without opening the file.
    dir.ensure_current_identity()?;
    for entry in std::fs::read_dir(dir.path())? {
        let entry = entry?;
        let name = entry.file_name();
        if is_trim_candidate(dir, shard, &name) {
            let metadata = entry.metadata()?;
            if metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            {
                record(
                    name,
                    metadata.len(),
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                );
            }
        }
    }
    dir.ensure_current_identity()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn scan_shard(
    dir: &PinnedDir,
    shard: &str,
    mut record: impl FnMut(OsString, u64, SystemTime),
) -> io::Result<()> {
    for name in dir.list_names()? {
        if is_trim_candidate(dir, shard, &name) {
            let metadata = dir.open_file(&name, false)?.metadata()?;
            record(
                name,
                metadata.len(),
                metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_cache_separates_formats_and_refuses_corrupt_or_unlasting_results() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-cache").unwrap();
        let key = Key::new(directory.path(), Format::Word, ContentKey::of(b"made-up"));
        let other = Key::new(directory.path(), Format::Pdf, key.content);
        let mut writes = Writes::default();
        key.put(&Err(DocumentError::NotSupported), &mut writes);
        assert!(key.get().is_none());
        key.put(&Err(DocumentError::Protected), &mut writes);
        assert_eq!(key.get(), Some(Err(DocumentError::Protected)));
        assert!(other.get().is_none());

        let (shard, name) = key.location();
        let path = key.root.join(shard).join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x80;
        std::fs::write(&path, bytes).unwrap();
        assert!(key.get().is_none());
        key.put(&Err(DocumentError::Protected), &mut writes);
        assert_eq!(key.get(), Some(Err(DocumentError::Protected)));
    }

    #[test]
    fn document_cache_ages_use_marks_and_evicts_least_recently_used() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-cache").unwrap();
        let key = |n| Key::new(directory.path(), Format::Word, ContentKey::of(&[n]));
        let path = |key: &Key| {
            let (shard, name) = key.location();
            key.root.join(shard).join(name)
        };
        let old = key(1);
        let used = key(2);
        let new = key(3);
        let error = Err(DocumentError::Protected);
        let mut writes = Writes::default();
        old.put(&error, &mut writes);
        used.put(&error, &mut writes);
        let past = SystemTime::now() - 2 * TOUCH_INTERVAL;
        for key in [&old, &used] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path(key))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        assert_eq!(used.get(), Some(error.clone()));
        let metadata = std::fs::metadata(path(&used)).unwrap();
        let touched = metadata.modified().unwrap();
        assert!(touched > past);
        assert_eq!(used.get(), Some(error.clone()));
        assert_eq!(
            std::fs::metadata(path(&used)).unwrap().modified().unwrap(),
            touched
        );
        // A new AFT process checks the root on its first cached write.
        new.write(&error, 2 * metadata.len(), &mut Writes::default())
            .unwrap();
        assert!(old.get().is_none());
        assert_eq!(used.get(), Some(error.clone()));
        assert_eq!(new.get(), Some(error));
    }

    #[test]
    fn document_cache_reader_ended_expires_one_day_after_write_even_if_read() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-cache").unwrap();
        let key = Key::new(directory.path(), Format::Word, ContentKey::of(b"made-up"));
        let error = Err(DocumentError::ReaderEnded {
            what: "reader timed out".into(),
        });
        let mut writes = Writes::default();
        key.put(&error, &mut writes);
        let (shard, name) = key.location();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(key.root.join(shard).join(name))
            .unwrap();
        file.set_modified(SystemTime::now() - READER_ENDED_TTL + 2 * TOUCH_INTERVAL)
            .unwrap();
        let written = file.metadata().unwrap().modified().unwrap();
        assert_eq!(key.get(), Some(error.clone()));
        assert_eq!(file.metadata().unwrap().modified().unwrap(), written);
        file.set_modified(SystemTime::now() - READER_ENDED_TTL - TOUCH_INTERVAL)
            .unwrap();
        assert!(key.get().is_none());
        drop(file);
        key.put(&error, &mut writes);
        assert_eq!(key.get(), Some(error));
    }

    #[test]
    fn document_cache_trims_on_first_write_and_after_another_128_mib_per_root() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-cache").unwrap();
        let key = |n| Key::new(directory.path(), Format::Word, ContentKey::of(&[n]));
        let first = key(1);
        let second = key(2);
        let third = key(3);
        let error = Err(DocumentError::Protected);

        let mut writes = Writes::default();
        first.put(&error, &mut writes);
        let (shard, name) = first.location();
        let metadata = std::fs::metadata(first.root.join(shard).join(name)).unwrap();
        let bytes = metadata.len();
        second.write(&error, bytes, &mut writes).unwrap();
        // A small write can exceed the budget without a walk. Walking on
        // every write would have removed one of the files already.
        assert_eq!(first.get(), Some(error.clone()));
        assert_eq!(second.get(), Some(error.clone()));
        assert_eq!(writes.0.get(&first.root), Some(&bytes));
        assert!(writes.should_trim(&first.root.join("other"), bytes));
        assert_eq!(writes.0.get(&first.root), Some(&bytes));

        assert!(!writes.should_trim(&first.root, TRIM_INTERVAL_BYTES - 2 * bytes));
        let old = SystemTime::now() - 2 * TOUCH_INTERVAL;
        for key in [&first, &second] {
            let (shard, name) = key.location();
            std::fs::OpenOptions::new()
                .write(true)
                .open(key.root.join(shard).join(name))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        third.write(&error, bytes, &mut writes).unwrap();
        assert!(first.get().is_none());
        assert!(second.get().is_none());
        assert_eq!(third.get(), Some(error));
        assert_eq!(writes.0.get(&third.root), Some(&0));
    }
}

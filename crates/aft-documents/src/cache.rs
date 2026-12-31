use std::ffi::OsStr;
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
const TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);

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
            || !is_lasting(&result)
        {
            return None;
        }
        mark_recent(&dir, name, metadata.modified().ok());
        Some(result.map(Arc::new))
    }

    pub(crate) fn put(&self, result: &Cached) {
        if is_lasting(result) {
            // A missing or unwritable cache must not lose the answer in hand.
            let _ = self.write(result, MAX_CACHE_BYTES);
        }
    }

    fn write(&self, result: &Cached, budget: u64) -> io::Result<()> {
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
        // One budget across all AFT processes. Readers don't need this lock:
        // a writer publishes by rename and eviction only removes whole files.
        lock.lock()?;
        make_room(&root, &shard, &name, budget - bytes.len() as u64)?;
        let dir = root.open_dir_at(OsStr::new(&shard))?;
        atomic_replace_with_hooks(
            &dir,
            OsStr::new(&name),
            &bytes,
            ReplaceSync::None,
            &mut NoReplaceHooks,
        )
    }
}

fn is_lasting<T>(result: &Result<T, DocumentError>) -> bool {
    !matches!(result, Err(DocumentError::NotSupported))
}

fn mark_recent(dir: &PinnedDir, name: &OsStr, modified: Option<SystemTime>) {
    let now = SystemTime::now();
    if modified
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= TOUCH_INTERVAL)
    {
        if let Ok(file) = dir.open_file(name, true) {
            let _ = file.set_modified(now);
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

fn make_room(
    root: &PinnedDir,
    target_shard: &str,
    target_name: &str,
    budget: u64,
) -> io::Result<()> {
    let mut total = 0u64;
    let mut entries = Vec::new();
    for shard in root.list_names()? {
        let Some(shard_name) = shard.to_str().filter(|s| s.len() == 2 && is_hex(s)) else {
            continue;
        };
        let Ok(dir) = root.open_dir_at(&shard) else {
            continue;
        };
        for name in dir.list_names()? {
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with(".aft-tmp-") {
                // The lock excludes writers, so only a stopped writer can
                // have left a staging file here.
                let _ = dir.remove_file(&name);
            }
            if !is_entry(name_str, shard_name)
                || (shard_name == target_shard && name_str == target_name)
            {
                continue;
            }
            let metadata = dir.open_file(&name, false)?.metadata()?;
            total = total.saturating_add(metadata.len());
            let used = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((used, shard.clone(), name, metadata.len()));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_cache_separates_formats_and_refuses_corrupt_or_unlasting_results() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-cache").unwrap();
        let key = Key::new(directory.path(), Format::Word, ContentKey::of(b"made-up"));
        let other = Key::new(directory.path(), Format::Pdf, key.content);
        key.put(&Err(DocumentError::NotSupported));
        assert!(key.get().is_none());
        key.put(&Err(DocumentError::Protected));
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
        key.put(&Err(DocumentError::Protected));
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
        old.put(&error);
        used.put(&error);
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
        new.write(&error, 2 * metadata.len()).unwrap();
        assert!(old.get().is_none());
        assert_eq!(used.get(), Some(error.clone()));
        assert_eq!(new.get(), Some(error));
    }
}

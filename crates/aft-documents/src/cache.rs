use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use aft_base::atomic_replace::{atomic_replace_with_hooks, NoReplaceHooks, ReplaceSync};
use aft_base::cache_location::{pin_cache_child_directory, refuse_durable_cache_write};
use aft_base::pinned_dir::PinnedDir;
use aft_base::private_storage;
use aft_store::{ContentKey, Digest128};
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::scans::ScanLayer;
use crate::{process::MAX_ANSWER_BYTES, DocumentError, DocumentText, Format, ScanSummary};
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
use crate::{
    scans::{ScanPage, ScanReading, ScanUpdate},
    Limits,
};

pub(crate) type Cached = Result<Arc<DocumentText>, DocumentError>;
const MAX_CACHE_BYTES: u64 = 2 << 30;
const TRIM_INTERVAL_BYTES: u64 = 128 << 20;
const TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const READER_ENDED_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SCAN_HEADER: usize = 2048;

/// Compressed bytes written since this process last tried to trim each root.
#[derive(Default)]
pub(crate) struct Writes {
    bytes: HashMap<PathBuf, u64>,
    #[cfg(windows)]
    folders: Option<WriteFolders>,
}

impl Writes {
    fn should_trim(&mut self, root: &Path, written: u64) -> bool {
        if let Some(total) = self.bytes.get_mut(root) {
            *total = total.saturating_add(written);
            if *total < TRIM_INTERVAL_BYTES {
                return false;
            }
            *total = 0;
        } else {
            self.bytes.insert(root.to_owned(), 0);
        }
        true
    }
}

/// Keep only one document write namespace and its two-digit shards open.
/// An identity check at reuse catches a removal, exchange, or remount, and the
/// atomic publication still checks the shard around creation and rename.
#[cfg(windows)]
struct WriteFolders {
    root: Arc<PinnedDir>,
    shards: HashMap<String, Arc<PinnedDir>>,
}

#[cfg(windows)]
impl Writes {
    fn write_folders(
        &mut self,
        root: &Path,
        shard: &str,
    ) -> io::Result<(Arc<PinnedDir>, Arc<PinnedDir>)> {
        let path = root.join(shard);
        refuse_durable_cache_write(&path)?;
        if self.folders.as_ref().is_none_or(|held| {
            held.root.path() != root || held.root.ensure_current_identity().is_err()
        }) {
            self.folders = None;
            private_storage::create_dir_all(root)?;
            self.folders = Some(WriteFolders {
                root: Arc::new(pin_cache_child_directory(root)?),
                shards: HashMap::new(),
            });
        }
        let held = self.folders.as_mut().unwrap();
        if let Some(dir) = held.shards.get(shard) {
            if dir.ensure_current_identity().is_ok() {
                return Ok((Arc::clone(&held.root), Arc::clone(dir)));
            }
            held.shards.remove(shard);
        }
        private_storage::create_dir_all(&path)?;
        let dir = Arc::new(pin_cache_child_directory(&path)?);
        held.shards.insert(shard.to_owned(), Arc::clone(&dir));
        Ok((Arc::clone(&held.root), dir))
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
            Format::OpenText => "odt",
            Format::OpenPresentation => "odp",
            Format::PowerPoint => "powerpoint",
            Format::Epub => "epub",
            Format::Email => "email",
            Format::Mailbox => "mailbox",
            Format::Pdf => "pdf",
            Format::Jpeg => "jpeg",
            Format::Png => "png",
            Format::Webp => "webp",
            Format::Tiff => "tiff",
            #[cfg(target_os = "macos")]
            Format::Heic => "heic",
            Format::Unsupported(probe) => probe.cache_key(),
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
        let result: Result<DocumentText, DocumentError> = decode(file)?;
        if result.as_ref().is_ok_and(|text| text.format != self.format) || !is_cacheable(&result) {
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

    pub(crate) fn put_shared(&self, result: &Cached, writes: &Mutex<Writes>) {
        if is_cacheable(result) {
            #[cfg(windows)]
            let _ = self.write_windows(result, MAX_CACHE_BYTES, writes);
            #[cfg(not(windows))]
            let _ = self.write_and_trim(result, MAX_CACHE_BYTES, |written| {
                writes.lock().unwrap().should_trim(&self.root, written)
            });
        }
    }

    #[cfg(windows)]
    fn write_windows(
        &self,
        result: &Cached,
        budget: u64,
        writes: &Mutex<Writes>,
    ) -> io::Result<()> {
        let bytes = encode(&result.as_ref().map(Arc::as_ref))?;
        if bytes.len() as u64 > budget {
            return Ok(());
        }
        let (shard, name) = self.location();
        let (root, dir) = writes.lock().unwrap().write_folders(&self.root, &shard)?;
        let lock_name = OsStr::new("write.lock");
        let lock = match root.open_file(lock_name, true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match root.open_new_file(lock_name) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        root.open_file(lock_name, true)?
                    }
                    created => created?,
                }
            }
            opened => opened?,
        };
        // Native-text entries are whole replacements. Other publishers can
        // proceed, but trimming must not remove one of their temporary files.
        lock.lock_shared()?;
        root.ensure_current_identity()?;
        let mut trim_due = false;
        Self::publish(&root, &dir, OsStr::new(&name), &bytes, budget, |written| {
            trim_due = writes.lock().unwrap().should_trim(&self.root, written);
            false
        })?;
        if trim_due {
            lock.unlock()?;
            lock.lock()?;
            root.ensure_current_identity()?;
            trim(&root, budget)?;
        }
        Ok(())
    }

    fn write(&self, result: &Cached, budget: u64, writes: &mut Writes) -> io::Result<()> {
        self.write_and_trim(result, budget, |written| {
            writes.should_trim(&self.root, written)
        })
    }

    fn write_and_trim(
        &self,
        result: &Cached,
        budget: u64,
        should_trim: impl FnOnce(u64) -> bool,
    ) -> io::Result<()> {
        let bytes = encode(&result.as_ref().map(Arc::as_ref))?;
        if bytes.len() as u64 > budget {
            return Ok(());
        }

        let (shard, name) = self.location();
        self.lock_shard(&shard, |root, dir| {
            Self::publish(root, dir, OsStr::new(&name), &bytes, budget, should_trim)
        })
    }

    fn scan_location(&self, recogniser: &str) -> (String, String) {
        let (shard, base) = self.location();
        // The native entry has exactly its old name and contents. An older
        // reader can trim the sidecar, but will never open it as native text.
        (shard, format!("{base}-scan-{recogniser}"))
    }

    pub(crate) fn scans(&self, recogniser: &str) -> Option<ScanLayer> {
        self.scans_at(&format!("{recogniser}-geometry-1"))
            .or_else(|| self.scans_at(recogniser))
    }

    fn scans_at(&self, recogniser: &str) -> Option<ScanLayer> {
        let (shard, name) = self.scan_location(recogniser);
        let dir = pin_cache_child_directory(&self.root.join(shard)).ok()?;
        let name = OsStr::new(&name);
        let mut file = dir.open_file(name, false).ok()?;
        let modified = file.metadata().ok()?.modified().ok();
        let text = scan_payload(&mut file)?;
        mark_recent(&dir, name, modified);
        Some(text)
    }

    pub(crate) fn scan_summary(&self, recogniser: &str) -> Option<ScanSummary> {
        self.scan_summary_at(&format!("{recogniser}-geometry-1"))
            .or_else(|| self.scan_summary_at(recogniser))
    }

    fn scan_summary_at(&self, recogniser: &str) -> Option<ScanSummary> {
        let (shard, name) = self.scan_location(recogniser);
        let dir = pin_cache_child_directory(&self.root.join(shard)).ok()?;
        let name = OsStr::new(&name);
        let mut file = dir.open_file(name, false).ok()?;
        let modified = file.metadata().ok()?.modified().ok();
        let summary = serde_json::from_slice(&scan_header(&mut file)?).ok()?;
        mark_recent(&dir, name, modified);
        Some(summary)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn keep_scan(
        &self,
        recogniser: &str,
        page: u32,
        update: impl Into<ScanUpdate>,
        base: &DocumentText,
        writes: &mut Writes,
    ) -> io::Result<ScanLayer> {
        let update = update.into();
        let (_, legacy) = self.scan_location(recogniser);
        // Old versions look only for the old name. Keep that file intact so
        // they can still use their text or recognise the page independently.
        let (shard, name) = self.scan_location(&format!("{recogniser}-geometry-1"));
        let name = OsStr::new(&name);
        self.lock_shard(&shard, |root, dir| {
            let open = |name| dir.open_file(name, false).ok().and_then(scan_payload);
            let mut layer = open(name)
                .or_else(|| open(OsStr::new(&legacy)))
                .unwrap_or_default();
            let old = layer.pages.get(&page);
            let refresh = old.is_some_and(ScanPage::needs_geometry)
                && (matches!(&update.reading, ScanReading::Verdict(ScanPage::Text { geometry: Some(_), .. }))
                    || matches!((old, &update.reading), (Some(ScanPage::Rejected(_)), ScanReading::Verdict(ScanPage::Rejected(metrics))) if metrics.turns.is_some()));
            let remaining = Limits::default()
                .text_bytes
                .saturating_sub(base.text.len())
                .saturating_sub(layer.text_cost() - old.map_or(0, ScanPage::text_cost));
            let fits = matches!(&update.reading, ScanReading::Verdict(result) if result.text_cost() <= remaining);
            let retry = update.retry_marked && layer.reader_failed_pages.contains(&page);
            if old.is_none() || retry || refresh && fits {
                layer.record(page, update, remaining);
                self.publish_scan(root, dir, name, &layer, base, |written| {
                    writes.should_trim(&self.root, written)
                })?;
            }
            Ok(layer)
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn keep_page_model(
        &self,
        recogniser: &str,
        page: u32,
        result: crate::page_model::SavedPage,
        base: &DocumentText,
        writes: &Mutex<Writes>,
    ) -> io::Result<()> {
        let (shard, name) = self.scan_location(&format!("{recogniser}-geometry-1"));
        let name = OsStr::new(&name);
        self.lock_shard(&shard, |root, dir| {
            let mut layer = dir
                .open_file(name, false)
                .ok()
                .and_then(scan_payload)
                .unwrap_or_default();
            if layer.pages.contains_key(&page) {
                layer.model.0.insert(page, result);
                // As in `put_shared`, the counter is locked after the shard.
                self.publish_scan(root, dir, name, &layer, base, |written| {
                    writes.lock().unwrap().should_trim(&self.root, written)
                })?;
            }
            Ok(())
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    fn publish_scan(
        &self,
        root: &PinnedDir,
        dir: &PinnedDir,
        name: &OsStr,
        layer: &ScanLayer,
        base: &DocumentText,
        should_trim: impl FnOnce(u64) -> bool,
    ) -> io::Result<()> {
        let Some(merged) = layer.apply(base) else {
            return Ok(());
        };
        // Keep the text and its filter in one atomic publication. Search can
        // read the small header without expanding either OCR layer.
        let header = serde_json::to_vec(&ScanSummary::new(&merged))?;
        if header.len() > MAX_SCAN_HEADER {
            return Err(io::Error::other(
                "document scan metadata exceeded its limit",
            ));
        }
        let mut bytes = (header.len() as u16).to_le_bytes().to_vec();
        bytes.extend_from_slice(ContentKey::of(&header).digest().as_bytes());
        bytes.extend_from_slice(&header);
        if layer.model.0.is_empty() && layer.reader_failed_pages.is_empty() {
            bytes.extend_from_slice(&encode(&layer.pages)?);
        } else {
            bytes.extend_from_slice(&encode(&ScanArchive {
                scan: &layer.pages,
                model: &layer.model,
                reader_failed_pages: layer.reader_failed_pages.clone(),
            })?);
        }
        if bytes.len() as u64 <= MAX_CACHE_BYTES {
            Self::publish(root, dir, name, &bytes, MAX_CACHE_BYTES, should_trim)?;
        }
        Ok(())
    }

    fn lock_shard<T>(
        &self,
        shard: &str,
        action: impl FnOnce(&PinnedDir, &PinnedDir) -> io::Result<T>,
    ) -> io::Result<T> {
        let path = self.root.join(shard);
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
        let dir = root.open_dir_at(OsStr::new(shard))?;
        action(&root, &dir)
    }

    fn publish(
        root: &PinnedDir,
        dir: &PinnedDir,
        name: &OsStr,
        bytes: &[u8],
        budget: u64,
        should_trim: impl FnOnce(u64) -> bool,
    ) -> io::Result<()> {
        atomic_replace_with_hooks(dir, name, bytes, ReplaceSync::None, &mut NoReplaceHooks)?;
        // A little overshoot is cheaper than scanning the entire cache after
        // every document, especially when small results arrive together.
        if should_trim(bytes.len() as u64) {
            trim(root, budget)?;
        }
        Ok(())
    }
}

fn scan_header(mut file: impl Read) -> Option<Vec<u8>> {
    let mut size = [0; 2];
    file.read_exact(&mut size).ok()?;
    let size = usize::from(u16::from_le_bytes(size));
    if size > MAX_SCAN_HEADER {
        return None;
    }
    let mut digest = [0; Digest128::LEN];
    file.read_exact(&mut digest).ok()?;
    let mut header = vec![0; size];
    file.read_exact(&mut header).ok()?;
    (ContentKey::of(&header).digest().as_bytes() == &digest).then_some(header)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ScanArchive<Scans, Model> {
    scan: Scans,
    model: Model,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    reader_failed_pages: BTreeSet<u32>,
}

fn scan_payload(mut file: impl Read) -> Option<ScanLayer> {
    scan_header(&mut file)?;
    let value: serde_json::Value = decode(file)?;
    if value.get("scan").is_some() {
        let archive: ScanArchive<_, _> = serde_json::from_value(value).ok()?;
        Some(ScanLayer {
            pages: archive.scan,
            model: archive.model,
            reader_failed_pages: archive.reader_failed_pages,
        })
    } else {
        Some(ScanLayer {
            pages: serde_json::from_value(value).ok()?,
            ..ScanLayer::default()
        })
    }
}

fn decode<T: DeserializeOwned>(file: impl Read) -> Option<T> {
    // Check the gzip trailer, including its checksum, by reading through EOF.
    // A length limit above JSON decoding also bounds a corrupt cache.
    let gz = MultiGzDecoder::new(file).take(MAX_ANSWER_BYTES as u64 + 1);
    let mut input = BufReader::new(gz);
    let value = serde_json::from_reader(&mut input).ok()?;
    (input.get_ref().limit() != 0).then_some(value)
}

fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    serde_json::to_writer(&mut gz, value)?;
    gz.finish()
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

    #[cfg(windows)]
    #[test]
    fn document_cache_native_writes_reuse_pins_and_repin_replaced_shards() {
        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-cache-pins").unwrap();
        let content = ContentKey::of(b"one shard");
        let first = Key::new(directory.path(), Format::Word, content);
        let second = Key::new(directory.path(), Format::Pdf, content);
        let (shard, _) = first.location();
        let writes = Mutex::new(Writes::default());
        let cached = Err(DocumentError::Protected);

        first.put_shared(&cached, &writes);
        let (root, dir) = {
            let writes = writes.lock().unwrap();
            let folders = writes.folders.as_ref().unwrap();
            (
                Arc::clone(&folders.root),
                Arc::clone(&folders.shards[&shard]),
            )
        };
        second.put_shared(&cached, &writes);
        {
            let writes = writes.lock().unwrap();
            let folders = writes.folders.as_ref().unwrap();
            assert!(Arc::ptr_eq(&root, &folders.root));
            assert!(Arc::ptr_eq(&dir, &folders.shards[&shard]));
        }
        assert_eq!(second.get(), Some(cached.clone()));

        let moved = directory.path().join("retired");
        std::fs::rename(dir.path(), &moved).unwrap();
        let third = Key::new(directory.path(), Format::Email, content);
        third.put_shared(&cached, &writes);
        assert_eq!(third.get(), Some(cached));
        assert!(!moved.join(third.location().1).exists());
        let writes = writes.lock().unwrap();
        let folders = writes.folders.as_ref().unwrap();
        assert!(Arc::ptr_eq(&root, &folders.root));
        assert!(!Arc::ptr_eq(&dir, &folders.shards[&shard]));
    }

    #[test]
    fn scan_sidecar_reader_failure_is_unreadable_to_old_readers() {
        use crate::{GapKind, Locator, PartKind, TextBuilder};

        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-cache").unwrap();
        let key = Key::new(
            directory.path(),
            Format::Pdf,
            ContentKey::of(b"broken reader"),
        );
        let mut builder = TextBuilder::new(1_000);
        builder.begin(
            PartKind::Page,
            "page 1",
            None,
            1,
            Locator::Page { number: 1 },
        );
        builder.gap(GapKind::PageWithoutText, Some("page 1".into()), 1);
        let base = builder.finish(Format::Pdf, None);
        key.keep_scan(
            "test-scan",
            1,
            ScanUpdate {
                reading: ScanReading::ReaderFailed,
                retry_marked: false,
            },
            &base,
            &mut Writes::default(),
        )
        .unwrap();
        assert_eq!(
            key.scans("test-scan").unwrap().reader_failed_pages,
            BTreeSet::from([1])
        );

        // AFT 0.91 and 0.92 take the archive branch when the payload has a
        // `scan` member. Their archive decoder sees only these two members.
        #[derive(serde::Deserialize)]
        struct OldArchive {
            scan: std::collections::BTreeMap<u32, ScanPage>,
            model: crate::page_model::ModelLayer,
        }
        let (shard, name) = key.scan_location("test-scan-geometry-1");
        let mut file = std::fs::File::open(key.root.join(shard).join(name)).unwrap();
        scan_header(&mut file).unwrap();
        let value: serde_json::Value = decode(file).unwrap();
        assert_eq!(value["reader_failed_pages"], serde_json::json!([1]));
        let old: OldArchive = serde_json::from_value(value).unwrap();
        assert!(matches!(old.scan[&1], ScanPage::Unreadable));
        assert!(old.model.0.is_empty());
    }

    #[test]
    fn scan_sidecar_publishes_filter_with_text_without_rewriting_the_native_cache() {
        use crate::{GapKind, Locator, PartKind, TextBuilder};

        let directory =
            private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-cache").unwrap();
        let key = Key::new(
            directory.path(),
            Format::Pdf,
            ContentKey::of(b"synthetic scan"),
        );
        let mut builder = TextBuilder::new(1_000);
        builder.begin(
            PartKind::Page,
            "page 1",
            None,
            1,
            Locator::Page { number: 1 },
        );
        builder.gap(GapKind::PageWithoutText, Some("page 1".into()), 1);
        let base = Arc::new(builder.finish(Format::Pdf, None));
        let mut writes = Writes::default();
        key.put(&Ok(Arc::clone(&base)), &mut writes);
        let (shard, name) = key.location();
        let native_path = key.root.join(shard).join(name);
        let native_bytes = std::fs::read(&native_path).unwrap();
        key.keep_scan(
            "macos-sample-1",
            1,
            ScanPage::Text {
                text: "peculiar zebras 437".into(),
                partial: false,
                metrics: crate::scans::ScanMetrics::default(),
                geometry: None,
            },
            &base,
            &mut writes,
        )
        .unwrap();
        let (_, new_name) = key.scan_location("macos-sample-1-geometry-1");
        let (shard, old_name) = key.scan_location("macos-sample-1");
        let old_path = key.root.join(&shard).join(old_name);
        let new_path = key.root.join(shard).join(new_name);
        assert!(!old_path.exists());
        std::fs::rename(&new_path, &old_path).unwrap();
        let legacy_bytes = std::fs::read(&old_path).unwrap();
        assert_eq!(std::fs::read(native_path).unwrap(), native_bytes);
        assert_eq!(key.get(), Some(Ok(Arc::clone(&base))));
        assert!(key.scans("macos-sample-2").is_none());
        assert!(key.scan_summary("macos-updated-1").is_none());
        let merged = key.scans("macos-sample-1").unwrap().apply(&base).unwrap();
        assert_eq!(merged.text.lines().nth(1), Some("peculiar zebras 437"));
        let summary = key.scan_summary("macos-sample-1").unwrap();
        assert_ne!(summary.trigrams, crate::trigrams::of_document(&base));
        assert_eq!(summary.totals.passages, 1);
        assert!(!summary.leaves_out_words);
        let again = key
            .keep_scan(
                "macos-sample-1",
                1,
                ScanPage::Unreadable,
                &base,
                &mut writes,
            )
            .unwrap();
        assert_eq!(again.apply(&base), Some(merged));
        assert!(!new_path.exists());
        let refreshed = key
            .keep_scan(
                "macos-sample-1",
                1,
                ScanPage::Text {
                    text: "peculiar zebras 437".into(),
                    partial: false,
                    metrics: crate::scans::ScanMetrics::default(),
                    geometry: Some(crate::scans::ScanGeometry {
                        turns: 2,
                        boxes: vec![[0.1, 0.2, 0.3, 0.4]],
                    }),
                },
                &base,
                &mut writes,
            )
            .unwrap();
        assert!(!refreshed.pages[&1].needs_geometry());
        let saved = key.scans("macos-sample-1").unwrap();
        assert!(
            matches!(&saved.pages[&1], ScanPage::Text { geometry: Some(geometry), .. } if geometry.turns == 2 && geometry.boxes == [[0.1, 0.2, 0.3, 0.4]])
        );
        assert!(new_path.exists());
        assert_eq!(std::fs::read(old_path).unwrap(), legacy_bytes);

        let counted = writes.bytes[&key.root];
        let writes = Mutex::new(writes);
        key.keep_page_model("macos-sample-1", 1, crate::page_model::SavedPage {
            fingerprint: "page-model-v1".into(), blocks_version: 1,
            rendered: Some("[table, read by a model]\n| Orchard | Count |\n| --- | --- |\n| quince | 437 |".into()),
            whole: true,
            blocks: vec![crate::page_model::Rect([3, 5, 120, 110])],
        }, &base, &writes).unwrap();
        // It adds to the same count, so a page alone doesn't walk the cache.
        assert!(writes.lock().unwrap().bytes[&key.root] > counted);
        let layered = key.scans("macos-sample-1").unwrap();
        assert_eq!(layered.model.0[&1].fingerprint, "page-model-v1");
        assert_eq!(
            layered.model.0[&1].blocks,
            [crate::page_model::Rect([3, 5, 120, 110])]
        );
        assert!(
            matches!(&layered.pages[&1], ScanPage::Text { text, .. } if text == "peculiar zebras 437")
        );
        let merged = layered.apply(&base).unwrap();
        assert!(merged.text.contains("| quince | 437 |"));
        let summary = key.scan_summary("macos-sample-1").unwrap();
        assert_eq!(summary.trigrams, crate::trigrams::of_document(&merged));
        assert_eq!(key.get(), Some(Ok(Arc::clone(&base))));
    }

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
        assert_eq!(writes.bytes.get(&first.root), Some(&bytes));
        assert!(writes.should_trim(&first.root.join("other"), bytes));
        assert_eq!(writes.bytes.get(&first.root), Some(&bytes));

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
        assert_eq!(writes.bytes.get(&third.root), Some(&0));
    }
}

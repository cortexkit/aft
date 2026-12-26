//! Removes downloaded pages whose lifetime is over.
//!
//! Storage maintenance runs this every minute until a pass through the cache
//! is finished, and starts a new pass once an hour. No tool call runs it: the
//! cache can hold tens of thousands of files.

use super::{cache_dir, content_path, meta_path, now_ms, CacheMeta, CACHE_TTL_MS};
use aft_base::clock::age_of_ms;
use aft_base::folder_pass::{FolderPass, PassTotals, Visit};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const META_SUFFIX: &str = ".meta.json";
/// Files one run looks at, and how long it may take.
const RUN_LIMIT: usize = 4_000;
const RUN_BUDGET: Duration = Duration::from_secs(2);

/// Held by a download while it saves its two files, and by the cleanup, for
/// one document at a time, from checking its age to removing it. Files are
/// removed by name, so without this a document saved in between would go too.
pub(super) static CACHE_FILES: RwLock<()> = RwLock::new(());

#[derive(Debug, Default)]
pub struct UrlCacheCleanup {
    pass: FolderPass,
}

impl UrlCacheCleanup {
    /// Look at the next files of the URL cache under `storage_dir`. Returns
    /// the totals once the whole cache has been looked at. A cached document
    /// counts once, however many files it has.
    pub fn run(&mut self, storage_dir: &Path) -> io::Result<Option<PassTotals>> {
        self.run_at(storage_dir, now_ms(), RUN_LIMIT)
    }

    fn run_at(
        &mut self,
        storage_dir: &Path,
        now: u64,
        limit: usize,
    ) -> io::Result<Option<PassTotals>> {
        self.pass
            .run(&cache_dir(storage_dir), limit, RUN_BUDGET, |entry, _| {
                visit(storage_dir, entry, now)
            })
    }
}

fn visit(storage_dir: &Path, entry: &fs::DirEntry, now: u64) -> Visit {
    let name = entry.file_name();
    let Some(name) = name.to_str() else {
        return Visit::Skipped;
    };
    // A document's files are `<hash><extension>`, `<hash>.meta.json`, and
    // either name with a `.tmp-` suffix while it is being written.
    let hash = name.split('.').next().unwrap_or_default();
    if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Visit::Skipped;
    }
    let _removing = CACHE_FILES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Reads the name itself, so a link is neither followed nor removed.
    let Some(written) = entry
        .metadata()
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|metadata| metadata.modified().ok())
    else {
        return Visit::Skipped;
    };
    if name.ends_with(META_SUFFIX) {
        return visit_document(storage_dir, entry, hash, written, now);
    }
    // A download writes the content first and its metadata right after, so a
    // young file without metadata is still being saved. An old one is left
    // from a download that was cut off or an earlier cleanup, and nothing
    // looks a document up except through its metadata.
    if !expired(written, now)
        || !fs::symlink_metadata(meta_path(storage_dir, hash))
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        return Visit::Skipped;
    }
    if fs::remove_file(entry.path()).is_ok() {
        Visit::Removed
    } else {
        Visit::Kept
    }
}

/// Remove a document whose lifetime is over: its content, then its metadata.
fn visit_document(
    storage_dir: &Path,
    entry: &fs::DirEntry,
    hash: &str,
    written: SystemTime,
    now: u64,
) -> Visit {
    // The metadata is written after the fetch time it records, so a young file
    // can't describe an expired document. Only old files are opened.
    if !expired(written, now) {
        return Visit::Kept;
    }
    let meta = fs::read_to_string(entry.path())
        .ok()
        .and_then(|content| serde_json::from_str::<CacheMeta>(&content).ok());
    if let Some(meta) = meta {
        if age_of_ms(meta.fetched_at, now).is_some_and(|age| age <= CACHE_TTL_MS) {
            return Visit::Kept;
        }
        if !meta.extension.contains(['/', '\\']) {
            let content = content_path(storage_dir, hash, &meta.extension);
            // A new download of the same page replaces the content before the
            // metadata. Young content under old metadata is that download, and
            // its caller is about to read the file.
            if fs::symlink_metadata(&content)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|replaced| !expired(replaced, now))
            {
                return Visit::Kept;
            }
            let _ = fs::remove_file(content);
        }
    }
    if fs::remove_file(entry.path()).is_ok() {
        Visit::Removed
    } else {
        Visit::Kept
    }
}

fn expired(written: SystemTime, now: u64) -> bool {
    let written = written
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
    // A file time far in the future has unknown age, so it is not kept as young.
    age_of_ms(written, now).is_none_or(|age| age > CACHE_TTL_MS)
}

#[cfg(test)]
mod tests {
    use super::super::URL_CACHE_FORMAT;
    use super::*;
    use std::path::PathBuf;

    const HOUR: u64 = 60 * 60 * 1000;

    /// Write a cached document whose files are `age` milliseconds old.
    fn document(storage: &Path, hash: &str, age: u64) -> [PathBuf; 2] {
        fs::create_dir_all(cache_dir(storage)).unwrap();
        let meta = CacheMeta {
            format_version: URL_CACHE_FORMAT,
            url: "https://example.com/a".to_string(),
            content_type: "text/markdown".to_string(),
            response_content_type: None,
            extension: ".md".to_string(),
            html_converted: None,
            html_refresh_target: None,
            fetched_at: now_ms() - age,
            download_truncated: false,
            downloaded_bytes: 4,
            total_bytes: Some(4),
        };
        let content = content_path(storage, hash, ".md");
        let meta_file = meta_path(storage, hash);
        file(&content, b"body", age);
        file(&meta_file, &serde_json::to_vec(&meta).unwrap(), age);
        [content, meta_file]
    }

    fn file(path: &Path, bytes: &[u8], age: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        set_age(path, age);
    }

    fn set_age(path: &Path, age: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_millis(age))
            .unwrap();
    }

    fn cleanup(storage: &Path) -> PassTotals {
        UrlCacheCleanup::default()
            .run(storage)
            .unwrap()
            .expect("the cache fits in one run")
    }

    #[test]
    fn expired_documents_and_old_content_without_metadata_are_removed() {
        let storage = tempfile::tempdir().unwrap();
        let storage = storage.path();
        let day = 24 * HOUR;
        let stale = document(storage, "00000000000000aa", day + HOUR);
        let fresh = document(storage, "00000000000000bb", day - HOUR);
        let cache = cache_dir(storage);
        let old_content = cache.join("00000000000000cc.html");
        let old_temporary = cache.join("00000000000000dd.md.tmp-1-ab");
        let unreadable = cache.join("00000000000000ee.meta.json");
        let being_saved = cache.join("00000000000000ff.md");
        let foreign = cache.join("notes.md");
        for (path, age) in [
            (&old_content, 2 * day),
            (&old_temporary, 2 * day),
            (&unreadable, 2 * day),
            (&being_saved, 0),
            (&foreign, 2 * day),
        ] {
            file(path, b"{", age);
        }

        assert_eq!(
            cleanup(storage),
            PassTotals {
                examined: 5,
                removed: 4
            }
        );
        for gone in [&old_content, &old_temporary, &unreadable]
            .into_iter()
            .chain(&stale)
        {
            assert!(!gone.exists(), "{gone:?}");
        }
        for kept in [&being_saved, &foreign].into_iter().chain(&fresh) {
            assert!(kept.exists(), "{kept:?}");
        }
        assert_eq!(
            cleanup(storage),
            PassTotals {
                examined: 1,
                removed: 0
            }
        );
    }

    #[test]
    fn a_page_being_downloaded_again_keeps_its_new_content() {
        let storage = tempfile::tempdir().unwrap();
        let [content, meta] = document(storage.path(), "00000000000000aa", 48 * HOUR);
        // The new content is saved; the old metadata is still there.
        set_age(&content, 0);
        assert_eq!(cleanup(storage.path()).removed, 0);
        assert!(content.exists() && meta.exists());
    }

    #[test]
    fn nothing_is_removed_while_a_download_saves_its_files() {
        let storage = tempfile::tempdir().unwrap();
        let files = document(storage.path(), "0123456789abcdef", 48 * HOUR);
        let saving = CACHE_FILES.read().unwrap();
        let root = storage.path().to_path_buf();
        let cleaning = std::thread::spawn(move || cleanup(&root));
        std::thread::sleep(Duration::from_millis(200));
        assert!(files.iter().all(|file| file.exists()));
        drop(saving);
        cleaning.join().unwrap();
        assert!(files.iter().all(|file| !file.exists()));
    }

    #[test]
    fn a_large_cache_is_cleaned_over_several_runs() {
        let storage = tempfile::tempdir().unwrap();
        for index in 0..5 {
            document(storage.path(), &format!("{index:016x}"), 48 * HOUR);
        }
        let mut cleanup = UrlCacheCleanup::default();
        let mut unfinished = 0;
        let totals = loop {
            match cleanup.run_at(storage.path(), now_ms(), 2).unwrap() {
                Some(totals) => break totals,
                None => unfinished += 1,
            }
            assert!(unfinished < 20);
        };
        assert!(unfinished >= 2);
        assert_eq!(
            totals,
            PassTotals {
                examined: 5,
                removed: 5
            }
        );
        assert_eq!(fs::read_dir(cache_dir(storage.path())).unwrap().count(), 0);
    }
}

#[cfg(test)]
mod future_mtime_tests {
    use super::*;
    use std::path::PathBuf;

    const NOW: u64 = 1_700_000_000_000;

    fn seed(storage: &Path, hash: &str, ext: &str, fetched_at: u64, mtime: u64) -> Vec<PathBuf> {
        fs::create_dir_all(cache_dir(storage)).unwrap();
        let content = content_path(storage, hash, ext);
        let mut paths = vec![content.clone()];
        if ext != ".tmp" {
            let meta = CacheMeta {
                format_version: super::super::URL_CACHE_FORMAT,
                url: "https://example.com/a".to_string(),
                content_type: "text/markdown".to_string(),
                response_content_type: None,
                extension: ext.to_string(),
                html_converted: None,
                html_refresh_target: None,
                fetched_at,
                download_truncated: false,
                downloaded_bytes: 4,
                total_bytes: Some(4),
            };
            let meta_file = meta_path(storage, hash);
            fs::write(&meta_file, serde_json::to_vec(&meta).unwrap()).unwrap();
            paths.push(meta_file);
        }
        fs::write(&content, b"body").unwrap();
        for path in &paths {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(mtime))
                .unwrap();
        }
        paths
    }

    #[test]
    fn future_dated_metadata_and_files_are_cleaned_at_set_clock() {
        let storage = tempfile::tempdir().unwrap();
        let hour = 60 * 60 * 1000;
        let day = 24 * hour;

        // Both mtime and fetched_at from the future.
        let future_both = seed(
            storage.path(),
            "00000000000000a1",
            ".md",
            NOW + hour,
            NOW + hour,
        );
        // Old mtime, future fetched_at inside metadata.
        let future_meta = seed(
            storage.path(),
            "00000000000000a2",
            ".md",
            NOW + hour,
            NOW - 2 * day,
        );
        // Future mtime on a leftover content file with no metadata.
        let future_orphan = seed(storage.path(), "00000000000000a3", ".tmp", 0, NOW + hour);
        // Ordinary fresh page is still kept.
        let fresh = seed(
            storage.path(),
            "00000000000000a4",
            ".md",
            NOW - hour,
            NOW - hour,
        );

        let totals = UrlCacheCleanup::default()
            .run_at(storage.path(), NOW, 100)
            .unwrap()
            .expect("cache fits in one pass");

        assert_eq!(totals.removed, 3);
        for gone in future_both.iter().chain(&future_meta).chain(&future_orphan) {
            assert!(!gone.exists(), "{gone:?} should have been removed");
        }
        assert!(fresh.iter().all(|file| file.exists()));
    }
}

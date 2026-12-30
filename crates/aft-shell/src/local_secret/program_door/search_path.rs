use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

type Stamp = Option<(u64, u64, i64, i64)>;

struct CachedPath {
    stamps: Vec<Stamp>,
    programs: HashMap<String, Option<PathBuf>>,
}

static CACHE: LazyLock<Mutex<HashMap<OsString, CachedPath>>> = LazyLock::new(Default::default);

pub(super) fn programs_on_path<'a>(
    path: &OsStr,
    cwd: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, PathBuf> {
    let directories: Vec<_> = std::env::split_paths(path).collect();
    if directories.iter().any(|dir| !dir.is_absolute()) {
        return names
            .into_iter()
            .filter_map(|name| find(&directories, cwd, name).map(|path| (name.into(), path)))
            .collect();
    }
    let stamps: Vec<_> = directories.iter().map(|dir| stamp(dir)).collect();
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    // Keep unbounded caller-supplied PATH values and custom names out of the
    // daemon's long-lived state. Eviction only costs the next lookup.
    if cache.len() >= 32 && !cache.contains_key(path) {
        cache.clear();
    }
    let cached = cache.entry(path.to_owned()).or_insert_with(|| CachedPath {
        stamps: stamps.clone(),
        programs: HashMap::new(),
    });
    if stamps != cached.stamps || cached.programs.len() > 512 {
        cached.stamps = stamps;
        cached.programs.clear();
    }
    names
        .into_iter()
        .filter_map(|name| {
            // Permissions and symlink targets can change without touching the PATH directory.
            let hit = cached
                .programs
                .get(name)
                .filter(|result| result.as_deref().is_none_or(executable));
            let result = if let Some(result) = hit {
                result.clone()
            } else {
                let result = find(&directories, cwd, name);
                cached.programs.insert(name.into(), result.clone());
                result
            };
            result.map(|path| (name.into(), path))
        })
        .collect()
}

fn stamp(directory: &Path) -> Stamp {
    let m = fs::metadata(directory).ok().filter(|m| m.is_dir())?;
    Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec()))
}

pub(super) fn find(directories: &[PathBuf], cwd: &Path, name: &str) -> Option<PathBuf> {
    directories
        .iter()
        .map(|dir| cwd.join(dir).join(name))
        .find(|path| executable(path))
}

pub(super) fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        && CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

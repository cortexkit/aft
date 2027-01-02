//! Install the checking `rm` and put it ahead of the user's PATH.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const ROOT: &str = "aft-guards";
const KEY_LEN: usize = 32;
const MODE: u32 = 0o500;
const TEMPLATE: &str = include_str!("rm_guard.sh");

struct Guard {
    script: Vec<u8>,
    key: String,
}

impl Guard {
    fn new(account_home: &Path, aft_home: &Path) -> Self {
        let script = render(account_home, aft_home);
        let mut hash = blake3::Hasher::new();
        hash.update(env!("CARGO_PKG_VERSION").as_bytes());
        hash.update(&script);
        let key = hash.finalize().to_hex()[..KEY_LEN].to_owned();
        Self { script, key }
    }

    fn directory(&self, storage: &Path) -> PathBuf {
        storage.join(ROOT).join(&self.key)
    }

    fn install(&self, storage: &Path) -> io::Result<PathBuf> {
        let directory = self.directory(storage);
        crate::private_storage::create_dir_all(storage)?;
        for path in [&storage.join(ROOT), &directory] {
            match crate::private_storage::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::other("the rm guard path is not a directory"));
            }
        }
        // Shells with no sandbox, and Linux Balanced/Standard without
        // bubblewrap, cannot enforce the write deny. Private paths and a
        // read-only script protect against accidents; the next launch repairs it.
        crate::private_storage::tighten_open_dir(storage, &directory);
        let directory = directory.canonicalize()?;
        if !fs::read_dir(&directory)?
            .all(|entry| entry.is_ok_and(|entry| entry.file_name() == "rm"))
        {
            return Err(io::Error::other(
                "the rm guard directory contains an unexpected entry",
            ));
        }
        let path = directory.join("rm");
        if self.has_script(&path) {
            return Ok(directory);
        }
        // A running shell always sees a complete executable, even when two
        // daemons install or repair the same version at the same time.
        let parent = directory.parent().expect("guard version has a parent");
        let mut replacement = tempfile::NamedTempFile::new_in(parent)?;
        replacement.write_all(&self.script)?;
        replacement
            .as_file()
            .set_permissions(fs::Permissions::from_mode(MODE))?;
        replacement.persist(path)?;
        Ok(directory)
    }

    fn has_script(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            // SAFETY: geteuid takes no arguments and cannot fail.
            let uid = unsafe { libc::geteuid() };
            meta.is_file()
                && meta.uid() == uid
                && meta.nlink() == 1
                && meta.permissions().mode() & 0o7777 == MODE
                && meta.len() == self.script.len() as u64
        }) && fs::read(path).is_ok_and(|bytes| bytes == self.script)
    }
}

fn render(account_home: &Path, aft_home: &Path) -> Vec<u8> {
    let mut rest = TEMPLATE;
    let mut script = Vec::with_capacity(rest.len() + 256);
    for (slot, value) in [("@ACCOUNT_HOME@", account_home), ("@AFT_HOME@", aft_home)] {
        let (before, after) = rest.split_once(slot).expect("the slots are in this order");
        script.extend_from_slice(before.as_bytes());
        quote(value, &mut script);
        rest = after;
    }
    script.extend_from_slice(rest.as_bytes());
    script
}

fn quote(value: &Path, script: &mut Vec<u8>) {
    script.push(b'\'');
    for &byte in value.as_os_str().as_bytes() {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.push(b'\'');
}

fn guard() -> io::Result<&'static Guard> {
    static GUARD: OnceLock<io::Result<Guard>> = OnceLock::new();
    GUARD
        .get_or_init(|| {
            let aft_home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute());
            // In a container, the account may have no entry with a home folder.
            let account_home = crate::production_storage::account_home()
                .or_else(|error| aft_home.clone().ok_or(error))?;
            let aft_home = aft_home.unwrap_or_else(|| account_home.clone());
            Ok(Guard::new(&account_home, &aft_home))
        })
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
}

pub(crate) fn prepare(storage: &Path) -> Option<PathBuf> {
    let problem = match guard().and_then(|guard| guard.install(storage)) {
        Ok(directory) if directory.to_str().is_some_and(|path| !path.contains(':')) => {
            return Some(directory);
        }
        Ok(_) => "its directory cannot be put in PATH".to_owned(),
        Err(error) => error.to_string(),
    };
    // Every command gets here, and the reason rarely goes away by itself.
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| crate::slog_warn!("rm guard unavailable: {problem}"));
    None
}

/// Verify the directory and contents selected by AFT, not a path supplied by
/// the agent. The host PATH verifier separately checks the directory chain.
pub(crate) fn verified(storage: &Path, directory: &Path) -> bool {
    let Ok(guard) = guard() else {
        return false;
    };
    let expected = guard.directory(storage);
    if directory != expected
        || ![directory, directory.parent().expect("version parent")]
            .into_iter()
            .all(|path| {
                fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.is_dir() && meta.permissions().mode() & 0o7777 == 0o700)
            })
    {
        return false;
    }
    fs::read_dir(directory).is_ok_and(|entries| {
        entries
            .into_iter()
            .all(|entry| entry.is_ok_and(|entry| entry.file_name() == "rm"))
    }) && guard.has_script(&directory.join("rm"))
}

pub(crate) fn allow_in_profile(
    profile: &mut crate::sandbox_profile::SandboxProfile,
    storage: &Path,
) {
    let Some(directory) = prepare(storage) else {
        return;
    };
    let root = directory
        .parent()
        .expect("guard version has a parent")
        .to_path_buf();
    profile.write_deny.push(root.clone());
    profile.data_policy.read_allow.push(directory);
    // Keep the entire guard folder read-only even when the profile would
    // normally let the shell write to the surrounding storage.
    #[cfg(target_os = "linux")]
    if let Some(mounts) = &mut profile.linux_mounts {
        mounts.read_only.push(root);
    }
}

pub(crate) fn is_protected_root(root: &Path, readable: &[PathBuf]) -> bool {
    readable
        .iter()
        .any(|entry| inherited_guard(entry) && entry.parent() == Some(root))
}

pub(crate) fn inherited_guard(path: &Path) -> bool {
    path.is_absolute()
        && path.parent().and_then(Path::file_name) == Some(OsStr::new(ROOT))
        && path.file_name().is_some_and(|name| {
            let bytes = name.as_bytes();
            bytes.len() == KEY_LEN && bytes.iter().all(u8::is_ascii_hexdigit)
        })
}

pub(crate) fn remove_from_snapshot(environment: &mut crate::sandbox_spawn::ChildEnvironment) {
    if let Some(path) = environment.get_mut(OsStr::new("PATH")) {
        *path = std::env::join_paths(std::env::split_paths(path).filter(|p| !inherited_guard(p)))
            .expect("existing PATH entries can be joined");
    }
}

/// A later shim may take precedence over user tools, but not over the rm guard.
pub(crate) fn with_extra_shim(
    path: &OsStr,
    shim: &Path,
) -> Result<OsString, std::env::JoinPathsError> {
    let mut entries = std::env::split_paths(path)
        .filter(|entry| entry != shim)
        .peekable();
    let guard = if entries.peek().is_some_and(|entry| inherited_guard(entry)) {
        entries.next()
    } else {
        None
    };
    std::env::join_paths(guard.into_iter().chain([shim.to_path_buf()]).chain(entries))
}

pub(crate) fn apply_path(environment: &mut HashMap<String, String>, directory: Option<&Path>) {
    let inherited = environment
        .get("PATH")
        .map(OsStr::new)
        .unwrap_or_else(|| crate::effective_path::effective_path());
    let mut changed = directory.is_some();
    let entries = std::env::split_paths(inherited).filter(|path| {
        let stale = inherited_guard(path);
        changed |= stale;
        !stale
    });
    let path = std::env::join_paths(directory.map(Path::to_path_buf).into_iter().chain(entries));
    if changed {
        // The guard directory has already been checked and the other entries
        // came from split_paths, so joining them cannot introduce a colon.
        let path = path.expect("valid rm guard PATH");
        environment.insert("PATH".into(), path.to_string_lossy().into_owned());
    }
}

#[cfg(test)]
#[path = "rm_guard_tests.rs"]
mod tests;

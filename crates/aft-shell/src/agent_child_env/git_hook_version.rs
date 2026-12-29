use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use crate::process_spawn::CommandExt as _;

const START_BUDGET: Duration = Duration::from_millis(50);
const PROBE_BUDGET: Duration = Duration::from_millis(200);

/// A pending entry is also a negative answer for other concurrent launches.
/// Only the launch that starts the probe may wait, and only briefly.
static ANSWERS: OnceLock<Mutex<HashMap<Identity, Option<bool>>>> = OnceLock::new();

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Identity {
    executable: FileStamp,
    #[cfg(target_os = "macos")]
    developer_git: Option<FileStamp>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct FileStamp {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    changed: i64,
}

impl FileStamp {
    fn read(path: PathBuf) -> Option<Self> {
        #[cfg(windows)]
        let (metadata, changed) = windows_file_stamp(&path)?;
        #[cfg(not(windows))]
        let metadata = fs::metadata(&path).ok()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            path,
            size: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(windows)]
            changed,
        })
    }
}

#[cfg(windows)]
fn windows_file_stamp(path: &Path) -> Option<(fs::Metadata, i64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };

    let file = fs::File::open(path).ok()?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the live file handle and appropriately sized writable structure
    // are valid for the duration of this call.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    (read != 0)
        .then(|| Some((file.metadata().ok()?, info.ChangeTime)))
        .flatten()
}

pub(super) fn supports_configured_hooks(environment: &HashMap<String, String>) -> bool {
    #[cfg(test)]
    if let Some(answer) = TEST_ANSWER.with(std::cell::Cell::get) {
        return answer;
    }
    let daemon_path = crate::effective_path::effective_path();
    let child_path = environment.get("PATH").map_or(daemon_path, OsStr::new);
    let removals = crate::shell_env_provider::removals(environment);
    if removals
        .iter()
        .any(|name| name.eq_ignore_ascii_case("PATH"))
    {
        return false;
    }
    #[cfg(windows)]
    if environment.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("PATHEXT")
            && std::env::var_os("PATHEXT").as_deref() != Some(OsStr::new(value))
    }) || removals
        .iter()
        .any(|name| name.eq_ignore_ascii_case("PATHEXT"))
    {
        return false;
    }
    let Some(daemon_git) = lookup(daemon_path) else {
        return false;
    };
    let Some(path) = fs::canonicalize(&daemon_git).ok() else {
        return false;
    };
    // Never start an executable chosen by a request's PATH outside its sandbox.
    if child_path != daemon_path
        && lookup(child_path)
            .and_then(|git| fs::canonicalize(git).ok())
            .as_ref()
            != Some(&path)
    {
        return false;
    }
    #[cfg(target_os = "macos")]
    let developer_git = if path == Path::new("/usr/bin/git") {
        // Apple's starter doesn't change on Command Line Tools updates. Include
        // the selected tool's stamp, and don't guess when selection is unclear.
        let inherited = std::env::var_os("DEVELOPER_DIR");
        if environment
            .get("DEVELOPER_DIR")
            .is_some_and(|value| inherited.as_deref() != Some(OsStr::new(value)))
            || removals.iter().any(|name| name == "DEVELOPER_DIR")
        {
            return false;
        }
        let Some(git) = apple_developer_git(inherited.as_deref()).and_then(FileStamp::read) else {
            return false;
        };
        Some(git)
    } else {
        None
    };
    let Some(executable) = FileStamp::read(path.clone()) else {
        return false;
    };
    let identity = Identity {
        executable,
        #[cfg(target_os = "macos")]
        developer_git,
    };
    let mut answers = answers_cache();
    if let Some(answer) = answers.get(&identity) {
        return answer.unwrap_or(false);
    }
    answers.insert(identity.clone(), None);
    drop(answers);

    let (send, receive) = mpsc::sync_channel(1);
    let _ = std::thread::Builder::new().spawn(move || {
        let supported = probe(&path);
        answers_cache().insert(identity, Some(supported));
        let _ = send.send(supported);
    });
    receive.recv_timeout(START_BUDGET).unwrap_or(false)
}

fn answers_cache() -> std::sync::MutexGuard<'static, HashMap<Identity, Option<bool>>> {
    ANSWERS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lookup(path: &OsStr) -> Option<PathBuf> {
    // Relative entries depend on the command's cwd, which is not the daemon's.
    if !std::env::split_paths(path).all(|entry| entry.is_absolute()) {
        return None;
    }
    let git = which::which_in("git", Some(path), Path::new("")).ok()?;
    #[cfg(windows)]
    if !git
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    Some(git)
}

#[cfg(target_os = "macos")]
fn apple_developer_git(overridden: Option<&OsStr>) -> Option<PathBuf> {
    let developer = if let Some(overridden) = overridden {
        let path = PathBuf::from(overridden);
        if path.extension() == Some(OsStr::new("app")) {
            path.join("Contents/Developer")
        } else {
            path
        }
    } else {
        fs::canonicalize("/var/db/xcode_select_link").unwrap_or_else(|_| {
            let xcode = PathBuf::from("/Applications/Xcode.app/Contents/Developer");
            if xcode.is_dir() {
                xcode
            } else {
                PathBuf::from("/Library/Developer/CommandLineTools")
            }
        })
    };
    developer
        .is_absolute()
        .then(|| developer.join("usr/bin/git"))
        .and_then(|git| fs::canonicalize(git).ok())
}

fn probe(git: &Path) -> bool {
    let child = Command::new(git)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_locked();
    child
        .and_then(|child| aft_base::git_probe::output_within(child, PROBE_BUDGET))
        .is_ok_and(|output| output.status.success() && supports_version(&output.stdout))
}

pub(super) fn supports_version(output: &[u8]) -> bool {
    let Some(version) = std::str::from_utf8(output)
        .ok()
        .and_then(|line| line.strip_prefix("git version "))
        .and_then(|line| line.split_ascii_whitespace().next())
    else {
        return false;
    };
    let mut parts = version.split('.');
    let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    (major, minor) >= (2, 54)
}

#[cfg(test)]
thread_local! {
    static TEST_ANSWER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn with_answer<T>(answer: bool, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ANSWER.set(self.0);
        }
    }
    let _reset = Reset(TEST_ANSWER.replace(Some(answer)));
    run()
}

#[cfg(test)]
#[test]
fn configured_hook_version_accepts_apple_and_windows_suffixes() {
    for version in [
        "git version 2.54.0 (Apple Git-157)",
        "git version 2.56.1.windows.1",
        "git version 3.0.0",
    ] {
        assert!(supports_version(version.as_bytes()), "{version}");
    }
    for version in [
        "git version 2.53.9",
        "git version 2",
        "git version unknown",
        "not git version 2.54.0",
    ] {
        assert!(!supports_version(version.as_bytes()), "{version}");
    }
}

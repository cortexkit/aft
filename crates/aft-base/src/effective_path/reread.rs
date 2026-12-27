//! Reads the search path again after the person changed where it is set, so
//! that a program installed later is found without restarting AFT.
//!
//! On macOS and Linux that is one of the login shell's start files; on Windows
//! it is `Path` in the registry. Only the serving process does this
//! ([`start`]). Before a command starts, [`check`] hands the comparison to a
//! short thread, at most once in [`CHECK_INTERVAL`]. The command doesn't wait:
//! it still gets the path that AFT had.

use std::ffi::OsString;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(not(any(unix, windows)))]
use other as platform;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(super) use platform::Source;
#[cfg(unix)]
pub(super) use unix::{StampedFile, StartFiles};

const CHECK_INTERVAL: Duration = Duration::from_secs(10);

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

struct Watch {
    last_check: Instant,
    /// Taken by the thread that is comparing now.
    source: Option<Source>,
}

fn watch() -> std::sync::MutexGuard<'static, Option<Watch>> {
    WATCH.lock().unwrap_or_else(|error| error.into_inner())
}

/// Start comparing `source` with what it was when AFT read the path.
pub(super) fn start(source: Source) {
    *watch() = Some(Watch {
        last_check: Instant::now(),
        source: Some(source),
    });
}

/// Start comparing the registry's `Path` with what it is now. Gives back the
/// path with the registry's folders that are missing in `path`: AFT gets its
/// path from the CortexKit service, which can have started before a program such
/// as Git was installed.
#[cfg(windows)]
pub(super) fn start_from_registry(path: &std::ffi::OsStr) -> Option<OsString> {
    let seen = windows::RegistryPath::read()?;
    let path = replace_folders(path, &[], &seen.folders()).unwrap_or_else(|| path.to_owned());
    start(Source {
        seen,
        path: path.clone(),
    });
    Some(path)
}

/// The search path as the registry holds it now, without AFT's own additions.
#[cfg(windows)]
pub(super) fn registry_path() -> Option<OsString> {
    if super::raw_path_for_tests() {
        return None;
    }
    std::env::join_paths(windows::RegistryPath::read()?.folders()).ok()
}

/// Compare in the background if the last comparison is old enough.
pub(super) fn check() {
    let Ok(mut guard) = WATCH.try_lock() else {
        return;
    };
    let Some(watch) = guard.as_mut() else {
        return;
    };
    if watch.last_check.elapsed() < CHECK_INTERVAL || watch.source.is_none() {
        return;
    }
    watch.last_check = Instant::now();
    // Holding the lock until the thread has started would make another
    // command wait for it, so the source goes along with the thread.
    let source = watch.source.take();
    drop(guard);
    let mut returned = Return(source);
    // If no thread can start, the closure is dropped and gives the source back.
    let _ = std::thread::Builder::new()
        .name("aft-search-path".into())
        .spawn(move || {
            if let Some(source) = returned.0.as_mut() {
                if let Some(path) = reread(source) {
                    super::publish(path);
                }
            }
        });
}

/// Puts the source back for the next comparison, also after a panic.
struct Return(Option<Source>);

impl Drop for Return {
    fn drop(&mut self) {
        if let Some(watch) = watch().as_mut() {
            watch.source = self.0.take();
        }
    }
}

/// The new search path if the source changed since it was last read and can be
/// read now. After a failed read the old path stays, and the next change is
/// what makes AFT try again.
pub(super) fn reread(source: &mut Source) -> Option<OsString> {
    let now = source.stamp()?;
    if now == source.seen {
        return None;
    }
    let path = source.read(&now);
    source.seen = now;
    path
}

#[cfg(unix)]
mod unix {
    use super::super::*;

    /// The state of one start file, or of a folder of them.
    pub(crate) type StampedFile = EffectivePathInput;

    /// The files that set the search path for a login shell. The places are
    /// settled once: AFT's own environment doesn't change while it runs.
    #[derive(Clone, Debug)]
    pub(crate) struct StartFiles {
        files: Vec<PathBuf>,
        /// Folders whose every file is read.
        folders: Vec<PathBuf>,
    }

    impl StartFiles {
        pub(crate) fn of(shell: &Path) -> Self {
            Self::with_environment(shell, crate::environment::non_empty_os_var)
        }

        pub(crate) fn with_environment(
            shell: &Path,
            getenv: impl Fn(&str) -> Option<OsString>,
        ) -> Self {
            let folder = |name| getenv(name).map(PathBuf::from).filter(|p| p.is_absolute());
            let home = folder("HOME");
            let config = folder("XDG_CONFIG_HOME").or_else(|| Some(home.as_ref()?.join(".config")));
            let mut files: Vec<PathBuf> = ["/etc/paths", "/etc/profile", "/etc/environment"]
                .map(PathBuf::from)
                .into();
            let mut folders = vec![PathBuf::from("/etc/paths.d")];
            let mut add = |folder: Option<&PathBuf>, names: &[&str]| {
                files.extend(
                    folder
                        .into_iter()
                        .flat_map(|folder| names.iter().map(move |name| folder.join(name))),
                );
            };
            let name = shell.file_name().and_then(|name| name.to_str());
            match name.map(str::to_ascii_lowercase).as_deref() {
                Some("zsh") => {
                    let names = ["zshenv", "zprofile", "zshrc", "zlogin"];
                    for system in ["/etc", "/etc/zsh"].map(PathBuf::from) {
                        add(Some(&system), &names);
                    }
                    let names = [".zshenv", ".zprofile", ".zshrc", ".zlogin"];
                    // `.zshenv` in the home folder often moves the others.
                    let moved = config.as_ref().map(|config| config.join("zsh"));
                    for person in [&home, &folder("ZDOTDIR"), &moved] {
                        add(person.as_ref(), &names);
                    }
                }
                Some("fish") => {
                    for fish in [
                        Some(PathBuf::from("/etc/fish")),
                        config.as_ref().map(|config| config.join("fish")),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        // `fish_add_path` saves its folders in `fish_variables`.
                        add(Some(&fish), &["config.fish", "fish_variables"]);
                        folders.push(fish.join("conf.d"));
                    }
                }
                _ => {
                    add(Some(&PathBuf::from("/etc")), &["bash.bashrc", "bashrc"]);
                    add(
                        home.as_ref(),
                        &[".bash_profile", ".bash_login", ".profile", ".bashrc"],
                    );
                }
            }
            Self { files, folders }
        }

        /// Each file's time and size now. Opens no file.
        pub(crate) fn stamp(&self) -> Vec<StampedFile> {
            let mut files = self.files.clone();
            for folder in &self.folders {
                files.push(folder.clone());
                let mut listed: Vec<_> = std::fs::read_dir(folder)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path())
                    .collect();
                listed.sort_unstable();
                files.extend(listed);
            }
            files.into_iter().map(stamp_file).collect()
        }
    }

    pub(crate) struct Source {
        pub(crate) files: StartFiles,
        pub(crate) seen: Vec<StampedFile>,
        /// The path that AFT itself was started with.
        pub(crate) inherited: OsString,
        pub(crate) cache_path: PathBuf,
    }

    impl Source {
        pub(super) fn stamp(&self) -> Option<Vec<StampedFile>> {
            Some(self.files.stamp())
        }

        pub(super) fn read(&self, now: &[StampedFile]) -> Option<OsString> {
            // Startup removes the folders of an outer AFT from the process's
            // path; they must not come back.
            let current = std::env::var_os("PATH").unwrap_or_default();
            let kept: HashSet<PathBuf> = std::env::split_paths(&current).collect();
            let base = std::env::join_paths(
                std::env::split_paths(&self.inherited).filter(|entry| kept.contains(entry)),
            )
            .ok()?;
            self.read_from(&base, now, LOGIN_SHELL_PATH_PROBE_TIMEOUT)
        }

        /// Ask the login shell again, starting from `base` and not from the
        /// path of the last read: a folder that was taken out of a start file
        /// must go away.
        pub(crate) fn read_from(
            &self,
            base: &OsStr,
            now: &[StampedFile],
            timeout: Duration,
        ) -> Option<OsString> {
            let budget = LOGIN_SHELL_PATH_PROBE_TOTAL_BUDGET.max(timeout);
            let result = probe_login_shells(Some(base), timeout, budget);
            let login = result.path.as_deref()?;
            let _ = write_effective_path_cache(
                &self.cache_path,
                &EffectivePathCache {
                    schema: EFFECTIVE_PATH_CACHE_SCHEMA,
                    shell: result.shell.to_string_lossy().into_owned(),
                    path: cacheable_login_path(login),
                    probed_at_unix: unix_timestamp_secs(),
                    inputs: shell_startup_inputs(&result.shell),
                    start_files: now.to_vec(),
                },
            );
            Some(complete_path(base, Some(login)))
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
    };

    /// The computer's and the person's `Path`, with variables such as
    /// `%USERPROFILE%` filled in.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct RegistryPath {
        computer: OsString,
        person: OsString,
    }

    impl RegistryPath {
        /// `None` if a value can't be read. A `Path` that isn't set is empty.
        pub(crate) fn read() -> Option<Self> {
            Some(Self {
                computer: value(
                    HKEY_LOCAL_MACHINE,
                    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                )?,
                person: value(HKEY_CURRENT_USER, "Environment")?,
            })
        }

        pub(super) fn folders(&self) -> Vec<std::path::PathBuf> {
            [&self.computer, &self.person]
                .into_iter()
                .flat_map(|path| std::env::split_paths(path))
                .collect()
        }
    }

    fn value(root: HKEY, key: &str) -> Option<OsString> {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (key, name) = (wide(key), wide("Path"));
        let mut buffer = vec![0u16; 2048];
        loop {
            let mut bytes = u32::try_from(buffer.len() * 2).ok()?;
            // SAFETY: both names end with a zero, and `buffer` holds `bytes`
            // writable bytes for the whole call.
            let status = unsafe {
                RegGetValueW(
                    root,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let end = buffer.iter().position(|unit| *unit == 0)?;
                    let path = OsString::from_wide(&buffer[..end]);
                    return Some(super::fill_in_profile(path, || {
                        crate::production_storage::account_home().ok()
                    }));
                }
                ERROR_FILE_NOT_FOUND => return Some(OsString::new()),
                // With variables to fill in, the size in the reply can be too
                // small, so grow by more than it asks for.
                ERROR_MORE_DATA if buffer.len() < 1 << 20 => {
                    let units = buffer.len().max(bytes as usize / 2) * 2;
                    buffer.resize(units, 0);
                }
                _ => return None,
            }
        }
    }

    pub(crate) struct Source {
        pub(crate) seen: RegistryPath,
        /// The path that AFT's processes get now.
        pub(crate) path: OsString,
    }

    impl Source {
        pub(super) fn stamp(&self) -> Option<RegistryPath> {
            RegistryPath::read()
        }

        pub(super) fn read(&mut self, now: &RegistryPath) -> Option<OsString> {
            let folders = now.folders();
            if folders.is_empty() {
                return None;
            }
            let path = super::replace_folders(&self.path, &self.seen.folders(), &folders)?;
            self.path = path.clone();
            Some(path)
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod other {
    pub(crate) struct Source {
        pub(crate) seen: (),
    }

    impl Source {
        pub(super) fn stamp(&self) -> Option<()> {
            None
        }

        pub(super) fn read(&self, _now: &()) -> Option<std::ffi::OsString> {
            None
        }
    }
}

/// `path` with `%USERPROFILE%` replaced. Windows fills it in from the variables
/// of this process, and the service starts `doctor` with hardly any. Without
/// it, a program that `winget` installed for this person is not found.
#[cfg(any(windows, test))]
fn fill_in_profile(
    path: OsString,
    profile: impl FnOnce() -> Option<std::path::PathBuf>,
) -> OsString {
    const NAME: &str = "%userprofile%";
    let Some(text) = path.to_str() else {
        return path;
    };
    let lower = text.to_ascii_lowercase();
    if !lower.contains(NAME) {
        return path;
    }
    let Some(profile) = profile() else {
        return path;
    };
    let mut filled = OsString::new();
    let mut end = 0;
    for (at, _) in lower.match_indices(NAME) {
        filled.push(&text[end..at]);
        filled.push(&profile);
        end = at + NAME.len();
    }
    filled.push(&text[end..]);
    filled
}

/// `path` without the folders of `before` that aren't in `now`, and with the
/// new ones of `now` beside their neighbours there, because the first folder
/// that holds a program wins. Folders that came from elsewhere, such as the
/// program that started AFT, stay where they are.
#[cfg(any(windows, test))]
fn replace_folders(
    path: &std::ffi::OsStr,
    before: &[std::path::PathBuf],
    now: &[std::path::PathBuf],
) -> Option<OsString> {
    let name = |folder: &std::path::Path| {
        folder
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    let position = |folders: &[std::path::PathBuf], folder: &std::path::Path| {
        folders.iter().position(|known| name(known) == name(folder))
    };
    let kept: Vec<_> = before
        .iter()
        .filter_map(|folder| position(now, folder))
        .collect();
    // The order in `path` can differ from the registry's from the start, so
    // only a change in the registry itself moves folders.
    let moved = !kept.is_sorted();
    let mut folders: Vec<_> = std::env::split_paths(path).collect();
    let first = folders
        .iter()
        .position(|folder| position(before, folder).is_some());
    folders.retain(|folder| {
        position(before, folder).is_none() || (!moved && position(now, folder).is_some())
    });
    let mut end = now
        .iter()
        .filter(|_| !moved)
        .find_map(|folder| position(&folders, folder))
        .or(first)
        .unwrap_or(folders.len());
    for folder in now.iter().filter(|folder| !folder.as_os_str().is_empty()) {
        match position(&folders, folder) {
            // Never go back: a folder that stands earlier for another reason
            // would take the new ones with it.
            Some(place) => end = end.max(place + 1),
            None => {
                folders.insert(end, folder.clone());
                end += 1;
            }
        }
    }
    std::env::join_paths(folders).ok()
}

#[cfg(test)]
#[path = "reread_tests.rs"]
mod tests;

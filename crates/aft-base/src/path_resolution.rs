use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Inspect each existing path component. For code files, stop at `/dev` or
/// `/proc` before a descriptor link can consult the scanner's own process.
/// Preserve missing components, but fail on other errors and link loops.
/// The result uses the usual name of a file that has two on macOS (see
/// `path_aliases`).
pub fn resolve(path: &Path, reject_streams: bool) -> Option<PathBuf> {
    resolve_with(path, reject_streams.then_some(None))
}

/// [`resolve`] for a code file of a scan whose project folder is `project`
/// (`None` when the code runs outside it), refusing the shell's streams.
pub fn resolve_code_file(path: &Path, project: Option<&Path>) -> Option<PathBuf> {
    resolve_with(path, Some(project))
}

/// A link a command in the line creates: where it will be (a physical path)
/// and the path it leads to, read from the link's folder when relative;
/// `None` when the scan can't tell.
pub type CreatedLink = (PathBuf, Option<PathBuf>);

/// A folder below which a command may create symlinks the scan can't see,
/// and whether the folder itself may become one (a copied or moved symlink
/// lands at that very path).
pub type Region = (PathBuf, bool);

/// Whether the system looks file names up in any letter case: macOS (APFS
/// and HFS+ by default) and Windows do.
pub const FOLD_CASE: bool = cfg!(any(target_os = "macos", windows));

/// Whether `path` is `root` or below it, comparing names in any letter case
/// when `fold_case` is set.
pub fn path_starts_with(path: &Path, root: &Path, fold_case: bool) -> bool {
    if !fold_case {
        return path.starts_with(root);
    }
    let fold = |path: &Path| -> Vec<String> {
        path.components()
            .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    fold(path).starts_with(&fold(root))
}

/// [`path_starts_with`] with the host's letter-case rule, both ways.
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_starts_with(a, b, FOLD_CASE) && path_starts_with(b, a, FOLD_CASE)
}

/// How a path resolves once the line's own links exist.
pub enum Created {
    Resolved(PathBuf),
    /// The path leads through a link whose target the scan can't tell.
    Unknown,
    /// The path can't be followed (a link loop or an unreadable folder).
    Failed,
}

/// [`resolve`] with stream folders allowed, where the `created` links exist
/// as well; one of them takes the place of anything at its location. A
/// path that reaches anything below one of the `regions` folders (or the
/// folder itself, when it may become a link), where links the scan can't
/// see may appear, is unknown.
pub fn resolve_with_created(path: &Path, created: &[CreatedLink], regions: &[Region]) -> Created {
    let mut stop = Stop::Failed;
    match resolve_walk(path, None, created, regions, &mut stop) {
        Some(resolved) => Created::Resolved(resolved),
        None if matches!(stop, Stop::Failed) => Created::Failed,
        None => Created::Unknown,
    }
}

/// Whether `path`, followed through the links on disk now, reaches a folder
/// the kernel gives each process for itself: `/proc/self`,
/// `/proc/thread-self`, `/proc/<pid>` or `/dev/fd`. The shell that runs the
/// command sees its own working folder, root and descriptors there, while
/// resolving the path here would read the scanner's, so such a path has no
/// place the scan can name.
pub fn reaches_own_process(path: &Path) -> bool {
    process_place(path, &[]).is_some()
}

/// The per-process folder (see [`reaches_own_process`]) where the walk of
/// `path` stops when the `created` links exist as well, and the part of the
/// path, with the links before it followed, that is left there.
pub fn process_place(path: &Path, created: &[CreatedLink]) -> Option<(PathBuf, PathBuf)> {
    let mut stop = Stop::Failed;
    resolve_walk(path, None, created, &[], &mut stop);
    match stop {
        Stop::Process(folder, rest) => Some((folder, rest)),
        Stop::Failed | Stop::Unknown => None,
    }
}

/// Whether the physical path `path` is one of the per-process folders
/// [`reaches_own_process`] lists, or below one.
pub fn own_process_folder(path: &Path) -> bool {
    let mut names = path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name),
        _ => None,
    });
    let Some(first) = names.next() else {
        return false;
    };
    let Some(second) = names.next().and_then(OsStr::to_str) else {
        return false;
    };
    if !path.has_root() {
        return false;
    }
    if first == "proc" {
        matches!(second, "self" | "thread-self")
            || (!second.is_empty() && second.bytes().all(|byte| byte.is_ascii_digit()))
    } else {
        first == "dev" && second == "fd"
    }
}

/// Why [`resolve_walk`] gave no path.
enum Stop {
    /// The path can't be followed.
    Failed,
    /// At a created link with no known target, or below a region.
    Unknown,
    /// At this per-process folder (see [`reaches_own_process`]), which the
    /// walk never follows, with this part of the path left.
    Process(PathBuf, PathBuf),
}

/// `streams` is `None` when stream folders are allowed, and otherwise holds
/// the project folder for [`stream_path_in`].
fn resolve_with(path: &Path, streams: Option<Option<&Path>>) -> Option<PathBuf> {
    resolve_walk(path, streams, &[], &[], &mut Stop::Failed)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// The names that walks on this thread have looked up.
    pub static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `stop` keeps its value unless the walk stops for one of the other
/// reasons of [`Stop`].
fn resolve_walk(
    path: &Path,
    streams: Option<Option<&Path>>,
    created: &[CreatedLink],
    regions: &[Region],
    stop: &mut Stop,
) -> Option<PathBuf> {
    struct Walk<'a> {
        links: usize,
        streams: Option<Option<&'a Path>>,
        created: &'a [CreatedLink],
        regions: &'a [Region],
        stop: &'a mut Stop,
    }
    fn walk(path: &Path, resolved: &mut PathBuf, state: &mut Walk<'_>) -> Option<()> {
        // The names after a link are left as well when its target stops.
        let follow = |target: &Path, resolved: &mut PathBuf, state: &mut Walk<'_>, rest: &Path| {
            let followed = walk(target, resolved, state);
            if let (None, Stop::Process(_, left)) = (followed, &mut *state.stop) {
                left.extend(rest);
            }
            followed
        };
        let mut components = path.components();
        while let Some(component) = components.next() {
            match component {
                Component::CurDir => continue,
                Component::ParentDir => {
                    resolved.pop();
                    continue;
                }
                Component::RootDir | Component::Prefix(_) => {
                    resolved.push(component.as_os_str());
                    continue;
                }
                Component::Normal(name) => resolved.push(name),
            }
            if own_process_folder(resolved) {
                let rest = components.as_path().to_owned();
                *state.stop = Stop::Process(resolved.clone(), rest);
                return None;
            }
            if let Some(project) = state.streams {
                if is_stream(resolved, project) {
                    return None;
                }
            }
            if state.regions.iter().any(|(root, itself)| {
                path_starts_with(resolved, root, FOLD_CASE)
                    && (*itself || !same_path(resolved, root))
            }) {
                *state.stop = Stop::Unknown;
                return None;
            }
            // Two different links made at one place: which one is there
            // when a path runs through it depends on the order the line
            // runs them in, and a later `rm` or `mv` may have taken either.
            let mut created = state
                .created
                .iter()
                .filter(|(location, _)| same_path(location, resolved));
            let first = created.next();
            if let Some((_, target)) = first {
                let contested = created.any(|(_, other)| other != target);
                let Some(target) = target.as_ref().filter(|_| !contested) else {
                    *state.stop = Stop::Unknown;
                    return None;
                };
                state.links = state.links.checked_sub(1)?;
                resolved.pop();
                follow(target, resolved, state, components.as_path())?;
                continue;
            }
            #[cfg(any(test, feature = "test-support"))]
            LOOKUPS.set(LOOKUPS.get() + 1);
            match std::fs::symlink_metadata(&resolved) {
                Ok(metadata) if metadata.is_symlink() => {
                    state.links = state.links.checked_sub(1)?;
                    let target = std::fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    follow(&target, resolved, state, components.as_path())?;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(())
    }

    if !path.is_absolute() {
        return None;
    }
    if crate::network_share::withheld(path) {
        return Some(crate::network_share::as_written(path));
    }
    let mut resolved = PathBuf::new();
    let mut state = Walk {
        links: 40,
        streams,
        created,
        regions,
        stop,
    };
    walk(path, &mut resolved, &mut state)?;
    Some(crate::path_aliases::fold(resolved))
}

fn is_stream(path: &Path, project: Option<&Path>) -> bool {
    stream_path_in(
        path,
        project,
        cfg!(windows),
        cfg!(any(target_os = "macos", windows)),
    )
}

/// [`stream_path_in`] for a path with no project folder to measure from.
#[cfg(any(test, feature = "test-support"))]
pub fn stream_path(path: &Path, windows: bool, fold_case: bool) -> bool {
    stream_path_in(path, None, windows, fold_case)
}

/// Whether `path` reaches the `/dev` or `/proc` the shell serves itself.
/// `windows` reads the path as Windows does, with both `/` and `\` as
/// separators. `fold_case` matches the folder names in any letter case, as
/// macOS and Windows look them up.
pub fn stream_path_in(path: &Path, project: Option<&Path>, windows: bool, fold_case: bool) -> bool {
    let stream_name = |name: &OsStr| {
        name == "dev"
            || name == "proc"
            || (fold_case
                && (name.eq_ignore_ascii_case("dev") || name.eq_ignore_ascii_case("proc")))
    };
    if windows {
        // The shell is an MSYS or Cygwin Bash, which serves `/dev` and
        // `/proc` itself. Its runtime also maps a Windows path under its own
        // install folder back to them: Git Bash runs piped input for
        // `C:\Program Files\Git\dev\stdin`. Every MSYS or Cygwin install
        // does this below its own root, and that root is not known here, so
        // a `dev` or `proc` folder anywhere in the path counts. A plain
        // `/dev/stdin` arrives joined onto the working folder's drive
        // (`C:\dev\stdin`) and is caught the same way.
        //
        // The folders that hold the project are the exception: the user
        // placed it there (`C:\dev\myrepo`), and the command can't change
        // that path the way it can change its working folder with `cd` or
        // the tool's `workdir`. Inside the project only the folders below its
        // root count, so `tools/dev/x.sh` still does, since a junction there
        // could lead into an MSYS root. The comparison is lexical, on paths
        // the scanner has already resolved the same way.
        let below = match project {
            Some(root) if root.starts_with(path) => return false,
            Some(root) => path.strip_prefix(root).unwrap_or(path),
            None => path,
        };
        let text = below.to_string_lossy();
        return text
            .split(['/', '\\'])
            .any(|name| stream_name(OsStr::new(name)));
    }
    // The first folder below the root.
    path.components()
        .find_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .is_some_and(stream_name)
}

/// Whether `path` is a different folder for every process, so a permission
/// for it may cover one call but must never be saved: saving resolves the
/// path in AFT's own process, which finds another folder there than the
/// command did, and a number under `/proc` is given to a new process once the
/// old one ends. `/proc` itself counts too: a saved permission for it would
/// cover the folders of every process. Windows has no such folders, so
/// `C:\proc\1` is an ordinary one there. Reads the links on the way, but
/// nothing in the process folder.
pub fn differs_per_process(path: &Path) -> bool {
    !cfg!(windows)
        && !crate::network_share::outside_allowance(path)
        && match resolve(path, false) {
            Some(resolved) => holds_process_folders(&resolved),
            None => reaches_own_process(path),
        }
}

/// [`differs_per_process`] for a path whose links are already resolved. It
/// never touches the disk.
pub fn resolved_differs_per_process(path: &Path) -> bool {
    !cfg!(windows) && (own_process_folder(path) || holds_process_folders(path))
}

/// Whether the physical path `path` is `/proc`, the folder that holds a
/// folder for each process.
fn holds_process_folders(path: &Path) -> bool {
    path == Path::new("/proc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_folders_of_a_process_differ_per_process() {
        let differs = !cfg!(windows);
        for path in [
            "/proc/self/cwd",
            "/proc/thread-self/root/etc",
            "/proc/4194305/cwd",
            "/proc/./self",
            "/dev/fd/3",
        ] {
            assert_eq!(differs_per_process(Path::new(path)), differs, "{path}");
            assert_eq!(resolved_differs_per_process(Path::new(path)), differs);
        }
        for path in [
            "/proc/sys/kernel",
            "/proc/meminfo",
            "/dev/null",
            "/usr/proc/self",
            "/usr/proc",
        ] {
            assert!(!differs_per_process(Path::new(path)), "{path}");
            assert!(!resolved_differs_per_process(Path::new(path)), "{path}");
        }
    }

    /// A saved permission for `/proc` would cover every process folder in it.
    #[test]
    fn the_folder_of_all_processes_counts_like_one_of_them() {
        let counts = !cfg!(windows);
        for path in ["/proc", "/proc/", "/usr/../proc"] {
            assert_eq!(differs_per_process(Path::new(path)), counts, "{path}");
        }
        assert_eq!(resolved_differs_per_process(Path::new("/proc")), counts);
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("procs");
            std::os::unix::fs::symlink("/proc", &link).unwrap();
            assert!(differs_per_process(&link));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_a_process_folder_differs_per_process() {
        let dir = tempfile::tempdir().unwrap();
        let link = |target: &str, name: &str| {
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            link
        };
        let me = link("/proc/self", "me");
        assert!(differs_per_process(&me.join("cwd")));
        assert!(differs_per_process(&link("me/cwd", "work")));
        assert!(!differs_per_process(&link("/usr", "usr").join("lib")));
    }
}

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Inspect each existing path component. For code files, stop at `/dev` or
/// `/proc` before a descriptor link can consult the scanner's own process.
/// Preserve missing components, but fail on other errors and link loops.
pub(super) fn resolve(path: &Path, reject_streams: bool) -> Option<PathBuf> {
    resolve_with(path, reject_streams.then_some(None))
}

/// [`resolve`] for a code file of a scan whose project folder is `project`
/// (`None` when the code runs outside it), refusing the shell's streams.
pub(super) fn resolve_code_file(path: &Path, project: Option<&Path>) -> Option<PathBuf> {
    resolve_with(path, Some(project))
}

/// A link a command in the line creates: where it will be (a physical path)
/// and the path it leads to, read from the link's folder when relative;
/// `None` when the scan can't tell.
pub(super) type CreatedLink = (PathBuf, Option<PathBuf>);

/// A folder below which a command may create symlinks the scan can't see,
/// and whether the folder itself may become one (a copied or moved symlink
/// lands at that very path).
pub(super) type Region = (PathBuf, bool);

/// Whether the system looks file names up in any letter case: macOS (APFS
/// and HFS+ by default) and Windows do.
pub(super) const FOLD_CASE: bool = cfg!(any(target_os = "macos", windows));

/// Whether `path` is `root` or below it, comparing names in any letter case
/// when `fold_case` is set.
pub(super) fn path_starts_with(path: &Path, root: &Path, fold_case: bool) -> bool {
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
pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    path_starts_with(a, b, FOLD_CASE) && path_starts_with(b, a, FOLD_CASE)
}

/// How a path resolves once the line's own links exist.
pub(super) enum Created {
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
pub(super) fn resolve_with_created(
    path: &Path,
    created: &[CreatedLink],
    regions: &[Region],
) -> Created {
    let mut unknown = false;
    match resolve_walk(path, None, created, regions, &mut unknown) {
        Some(resolved) => Created::Resolved(resolved),
        None if unknown => Created::Unknown,
        None => Created::Failed,
    }
}

/// `streams` is `None` when stream folders are allowed, and otherwise holds
/// the project folder for [`stream_path_in`].
fn resolve_with(path: &Path, streams: Option<Option<&Path>>) -> Option<PathBuf> {
    resolve_walk(path, streams, &[], &[], &mut false)
}

/// `unknown` is set when the walk stops at a created link with no known
/// target or below a region.
fn resolve_walk(
    path: &Path,
    streams: Option<Option<&Path>>,
    created: &[CreatedLink],
    regions: &[Region],
    unknown: &mut bool,
) -> Option<PathBuf> {
    struct Walk<'a> {
        links: usize,
        streams: Option<Option<&'a Path>>,
        created: &'a [CreatedLink],
        regions: &'a [Region],
        unknown: &'a mut bool,
    }
    fn walk(path: &Path, resolved: &mut PathBuf, state: &mut Walk<'_>) -> Option<()> {
        for component in path.components() {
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
            if let Some(project) = state.streams {
                if is_stream(resolved, project) {
                    return None;
                }
            }
            if state.regions.iter().any(|(root, itself)| {
                path_starts_with(resolved, root, FOLD_CASE)
                    && (*itself || !same_path(resolved, root))
            }) {
                *state.unknown = true;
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
                    *state.unknown = true;
                    return None;
                };
                state.links = state.links.checked_sub(1)?;
                resolved.pop();
                walk(target, resolved, state)?;
                continue;
            }
            match std::fs::symlink_metadata(&resolved) {
                Ok(metadata) if metadata.is_symlink() => {
                    state.links = state.links.checked_sub(1)?;
                    let target = std::fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    walk(&target, resolved, state)?;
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
    let mut resolved = PathBuf::new();
    let mut state = Walk {
        links: 40,
        streams,
        created,
        regions,
        unknown,
    };
    walk(path, &mut resolved, &mut state)?;
    Some(resolved)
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
#[cfg(test)]
pub(super) fn stream_path(path: &Path, windows: bool, fold_case: bool) -> bool {
    stream_path_in(path, None, windows, fold_case)
}

/// Whether `path` reaches the `/dev` or `/proc` the shell serves itself.
/// `windows` reads the path as Windows does, with both `/` and `\` as
/// separators. `fold_case` matches the folder names in any letter case, as
/// macOS and Windows look them up.
pub(super) fn stream_path_in(
    path: &Path,
    project: Option<&Path>,
    windows: bool,
    fold_case: bool,
) -> bool {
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

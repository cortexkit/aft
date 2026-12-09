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
/// path that reaches anything below one of the `regions` folders, where
/// links the scan can't see may appear, is unknown.
pub(super) fn resolve_with_created(
    path: &Path,
    created: &[CreatedLink],
    regions: &[PathBuf],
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
    regions: &[PathBuf],
    unknown: &mut bool,
) -> Option<PathBuf> {
    struct Walk<'a> {
        links: usize,
        streams: Option<Option<&'a Path>>,
        created: &'a [CreatedLink],
        regions: &'a [PathBuf],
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
            if state
                .regions
                .iter()
                .any(|root| resolved.starts_with(root) && resolved != root)
            {
                *state.unknown = true;
                return None;
            }
            let created = state
                .created
                .iter()
                .find(|(location, _)| location == resolved);
            if let Some((_, target)) = created {
                let Some(target) = target else {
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

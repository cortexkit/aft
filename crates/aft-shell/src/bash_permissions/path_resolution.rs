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

/// `streams` is `None` when stream folders are allowed, and otherwise holds
/// the project folder for [`stream_path_in`].
fn resolve_with(path: &Path, streams: Option<Option<&Path>>) -> Option<PathBuf> {
    fn walk(
        path: &Path,
        resolved: &mut PathBuf,
        links: &mut usize,
        streams: Option<Option<&Path>>,
    ) -> Option<()> {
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
            if let Some(project) = streams {
                if is_stream(resolved, project) {
                    return None;
                }
            }
            match std::fs::symlink_metadata(&resolved) {
                Ok(metadata) if metadata.is_symlink() => {
                    *links = links.checked_sub(1)?;
                    let target = std::fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    walk(&target, resolved, links, streams)?;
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
    let mut remaining_links = 40;
    walk(path, &mut resolved, &mut remaining_links, streams)?;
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

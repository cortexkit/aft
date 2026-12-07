use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Inspect each existing path component. For code files, stop at `/dev` or
/// `/proc` before a descriptor link can consult the scanner's own process.
/// Preserve missing components, but fail on other errors and link loops.
pub(super) fn resolve(path: &Path, reject_streams: bool) -> Option<PathBuf> {
    fn walk(
        path: &Path,
        resolved: &mut PathBuf,
        links: &mut usize,
        reject_streams: bool,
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
            if reject_streams && is_stream(resolved) {
                return None;
            }
            match std::fs::symlink_metadata(&resolved) {
                Ok(metadata) if metadata.is_symlink() => {
                    *links = links.checked_sub(1)?;
                    let target = std::fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    walk(&target, resolved, links, reject_streams)?;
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
    walk(path, &mut resolved, &mut remaining_links, reject_streams)?;
    Some(resolved)
}

fn is_stream(path: &Path) -> bool {
    stream_path(path, cfg!(windows), cfg!(any(target_os = "macos", windows)))
}

/// Whether `path` reaches the `/dev` or `/proc` the shell serves itself.
/// `windows` reads the path as Windows does, with both `/` and `\` as
/// separators. `fold_case` matches the folder names in any letter case, as
/// macOS and Windows look them up.
pub(super) fn stream_path(path: &Path, windows: bool, fold_case: bool) -> bool {
    let stream_name = |name: &OsStr| {
        name == "dev"
            || name == "proc"
            || (fold_case
                && (name.eq_ignore_ascii_case("dev") || name.eq_ignore_ascii_case("proc")))
    };
    if windows {
        // The shell is an MSYS or Cygwin Bash, which serves `/dev` and
        // `/proc` itself, and a path such as `/dev/stdin` reaches this check
        // joined onto the working folder's drive (`C:\dev\stdin`), so the
        // drive prefix is skipped.
        let text = path.to_string_lossy();
        let mut names = text
            .split(['/', '\\'])
            .filter(|part| !part.is_empty() && !matches!(*part, "?" | ".") && !part.ends_with(':'));
        return names
            .next()
            .is_some_and(|name| stream_name(OsStr::new(name)));
    }
    // The first folder below the root.
    path.components()
        .find_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .is_some_and(stream_name)
}

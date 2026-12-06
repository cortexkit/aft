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
    if path.starts_with("/dev") || path.starts_with("/proc") {
        return true;
    }
    // macOS may look up the same directory with differently cased letters.
    cfg!(target_os = "macos")
        && path.components().nth(1).is_some_and(|component| {
            let name = component.as_os_str();
            name.eq_ignore_ascii_case("dev") || name.eq_ignore_ascii_case("proc")
        })
}

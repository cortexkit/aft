use std::path::{Component, Path};

/// A path already resolved by a file tool, with any Windows `\\?\` drive prefix removed.
pub fn native_path(path: &Path) -> Option<&str> {
    let path = path.to_str()?;
    #[cfg(windows)]
    let path = without_extended_drive(path);
    Some(path)
}

#[cfg(any(test, windows))]
fn without_extended_drive(path: &str) -> &str {
    path.strip_prefix(r"\\?\")
        .filter(|suffix| {
            let bytes = suffix.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1..3) == Some(b":\\")
        })
        .unwrap_or(path)
}

/// Project-relative paths use slashes. Outside paths retain their native spelling.
pub fn display_file_path(path: &Path, root: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let path = Path::new(native_path(path)?);
    let root = Path::new(native_path(root)?);
    let relative = if path.is_absolute() {
        match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => return Some(path.to_str()?.to_owned()),
        }
    } else {
        path
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => (),
            _ => return None,
        }
    }
    if parts.is_empty() {
        Some(".".into())
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_display_spelling_strips_the_extended_prefix_from_drive_paths() {
        for path in [
            r"C:\My project\# % file.rs",
            r"\\?\C:\My project\# % file.rs",
        ] {
            assert_eq!(without_extended_drive(path), r"C:\My project\# % file.rs");
        }
    }

    #[test]
    fn display_file_path_keeps_the_native_outside_path_and_raw_inside_name() {
        #[cfg(not(windows))]
        let (root, inside, outside, relative) = (
            "/root",
            "/root/src/space # %:.rs",
            "/else/space # %:.rs",
            "src/space # %:.rs",
        );
        #[cfg(windows)]
        let (root, inside, outside, relative) = (
            r"C:\root",
            r"\\?\C:\root\src\space # %.rs",
            r"\\?\D:\else\space # %.rs",
            "src/space # %.rs",
        );
        let root = Path::new(root);
        assert_eq!(
            display_file_path(Path::new(inside), root).as_deref(),
            Some(relative)
        );
        assert_eq!(
            display_file_path(Path::new(outside), root).as_deref(),
            native_path(Path::new(outside))
        );
    }
}

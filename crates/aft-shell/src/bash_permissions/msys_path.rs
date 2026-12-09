//! Git Bash paths on Windows.
//!
//! Git for Windows runs an MSYS2 bash, which reads `/c/Users/me` as
//! `C:\Users\me`, `/tmp` as the user's temp folder and any other absolute
//! path (`/usr/bin`, `/proj`) under its own install folder. Windows reads
//! none of them that way: `/c/x` has no drive, so joining it to the working
//! folder keeps only that folder's drive (`C:\c\x`). The scan maps such a
//! path the way the shell does before it resolves it; where it can't find
//! the shell's root, the path is unknown.

#[cfg(any(windows, test))]
use std::path::Path;

/// What the shell that runs the line makes of a path written in it.
// Only Windows builds map paths; elsewhere every path is `Same`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Native {
    /// A path Windows reads the same way, or any path on another system.
    Same,
    Mapped(String),
    /// A root-relative path in a shell that isn't a known MSYS2 one.
    Unknown,
}

pub(super) fn to_native(text: &str) -> Native {
    #[cfg(windows)]
    {
        if !text.starts_with('/') {
            return Native::Same;
        }
        map(text, msys_root().as_deref(), &std::env::temp_dir())
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Native::Same
    }
}

/// The install folder of the bash tool's shell when it is an MSYS2 one
/// (Git for Windows ships MSYS2), found from the bash executable: `bin` or
/// `usr\bin` below the folder that holds `usr\bin\msys-2.0.dll`.
#[cfg(windows)]
fn msys_root() -> Option<std::path::PathBuf> {
    static ROOT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let candidates =
            crate::windows_shell::bash_tool_candidates(crate::bash_background::BashShell::Bash);
        let crate::windows_shell::WindowsShell::Posix(bash) = candidates.first()? else {
            return None;
        };
        bash.ancestors()
            .skip(1)
            .take(3)
            .find(|root| root.join("usr").join("bin").join("msys-2.0.dll").is_file())
            .map(Path::to_path_buf)
    })
    .clone()
}

/// How an MSYS2 shell whose install folder is `root` (`None`: unknown) and
/// whose temp folder is `temp` reads the absolute path `text`.
#[cfg(any(windows, test))]
pub(super) fn map(text: &str, root: Option<&Path>, temp: &Path) -> Native {
    let Some(rest) = text.strip_prefix('/') else {
        return Native::Same;
    };
    // `//server/share` is a network path in both.
    if rest.starts_with(['/', '\\']) {
        return Native::Same;
    }
    let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));
    // Another shell (Cygwin, WSL) maps these paths its own way.
    let Some(root) = root else {
        return Native::Unknown;
    };
    let under = |base: &Path, tail: &str| {
        let base = base.to_string_lossy();
        let base = base.trim_end_matches(['\\', '/']);
        if tail.is_empty() {
            format!("{base}\\")
        } else {
            format!("{base}\\{}", tail.replace('/', "\\"))
        }
    };
    if first.len() == 1 && first.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        let drive = first.to_ascii_uppercase();
        return Native::Mapped(under(Path::new(&format!("{drive}:")), tail));
    }
    if first == "tmp" {
        return Native::Mapped(under(temp, tail));
    }
    Native::Mapped(under(root, rest))
}

#[cfg(test)]
mod tests {
    use super::{map, Native};
    use std::path::Path;

    #[test]
    fn git_bash_paths_map_to_their_windows_folders() {
        let root = Path::new(r"C:\Program Files\Git");
        let temp = Path::new(r"C:\Users\me\AppData\Local\Temp");
        let mapped = |text| map(text, Some(root), temp);
        for (text, expected) in [
            ("/c/Users/me/proj/w", r"C:\Users\me\proj\w"),
            ("/c", r"C:\"),
            ("/D/data", r"D:\data"),
            ("/tmp/x", r"C:\Users\me\AppData\Local\Temp\x"),
            ("/tmp", r"C:\Users\me\AppData\Local\Temp\"),
            ("/proj/x", r"C:\Program Files\Git\proj\x"),
            ("/usr/bin/env", r"C:\Program Files\Git\usr\bin\env"),
        ] {
            assert_eq!(mapped(text), Native::Mapped(expected.to_owned()), "{text}");
        }
        for text in ["relative/x", "C:/x", "//server/share/x", r"C:\x"] {
            assert_eq!(mapped(text), Native::Same, "{text}");
        }
        // Without an MSYS2 root the shell may map them differently.
        for text in ["/proj/x", "/c/x", "/tmp/x"] {
            assert_eq!(map(text, None, temp), Native::Unknown, "{text}");
        }
        assert_eq!(map("relative", None, temp), Native::Same);
    }
}

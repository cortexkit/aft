//! Windows extended-length path normalization.
//!
//! `std::fs::canonicalize` returns paths in the extended-length namespace on
//! Windows. Only DOS-drive and UNC names have a safe non-verbatim spelling;
//! other namespaces (for example `\\?\Volume{GUID}\`) must retain their prefix.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Render a path without a Windows verbatim prefix when it has a safe plain spelling.
/// Use only for display; file operations and path comparisons need the original path.
pub fn display_path_text(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(plain) = non_verbatim_path_text(&text) {
        return Cow::Owned(plain);
    }
    text
}

/// The spelling of `path` in every path field of a permission question, or
/// `None` when the question must not be asked because the path has no such
/// spelling. Unix paths are sent as they are.
pub fn consent_path_text(path: &Path) -> Option<Cow<'_, str>> {
    let text = path.to_str()?;
    #[cfg(windows)]
    return windows_consent_path_text(text).map(Cow::Owned);
    #[cfg(not(windows))]
    (text.starts_with('/') && !text.contains('\0')).then_some(Cow::Borrowed(text))
}

/// The Windows half of [`consent_path_text`], usable on every system:
/// `C:\folder\file` with a capital drive letter, or `\\server\share\folder`,
/// without a verbatim prefix, `.`, `..` or a trailing backslash (a whole drive
/// is `C:\`). The letter case of names stays as given.
///
/// Refuses relative paths, devices, alternate data streams, and names that
/// Windows would open under another name than the one shown.
pub fn windows_consent_path_text(path: &str) -> Option<String> {
    // Paths are compared as text on Windows, where a name that isn't valid
    // Unicode has already become one with replacement characters.
    if path.contains(['\0', char::REPLACEMENT_CHARACTER]) {
        return None;
    }
    let text = path.replace('/', "\\");
    let verbatim = [r"\\?\", r"\\??\", r"\??\"]
        .iter()
        .any(|prefix| text.starts_with(prefix));
    let plain = if verbatim {
        non_verbatim_path_text(&text)?
    } else {
        text
    };
    let (root, rest) = if let Some(tail) = plain.strip_prefix(r"\\") {
        let mut parts = tail.splitn(3, '\\');
        let mut name = || {
            parts
                .next()
                .filter(|name| !matches!(*name, "" | "." | ".." | "?") && !name.contains(':'))
        };
        let (server, share) = (name()?, name()?);
        (
            format!(r"\\{server}\{share}"),
            parts.next().unwrap_or_default(),
        )
    } else {
        let bytes = plain.as_bytes();
        if !(bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\')
        {
            return None;
        }
        (plain[..2].to_ascii_uppercase(), &plain[3..])
    };
    let mut names = Vec::new();
    for name in rest.split('\\') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            // Windows drops dots and spaces at the end of a name, and a colon
            // names a data stream of the file before it.
            name if name.ends_with(['.', ' ']) || name.contains(':') => return None,
            name => names.push(name),
        }
    }
    let names = names.join("\\");
    Some(match (names.is_empty(), root.starts_with('\\')) {
        (true, true) => root,
        _ => format!(r"{root}\{names}"),
    })
}

/// Normalize a Windows path for comparisons and Win32 APIs.
///
/// Valid DOS and UNC extended-length paths lose their verbatim prefix. Other
/// namespaces remain untouched because they cannot be represented safely
/// without that prefix. Separators and drive letter casing are also normalized.
pub fn normalize_windows_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy().replace('/', "\\");
    let mut normalized = non_verbatim_path_text(&raw).unwrap_or(raw);
    if normalized.as_bytes().get(1) == Some(&b':') {
        let drive = normalized.as_bytes()[0];
        if drive.is_ascii_lowercase() {
            normalized.replace_range(0..1, &(drive as char).to_ascii_uppercase().to_string());
        }
    }
    PathBuf::from(normalized)
}

/// Expand short (8.3) path components without replacing a link's name with its target.
/// This is only a comparison spelling, not a resolved permission identity.
#[cfg(windows)]
pub(crate) fn long_path_spelling(path: &Path) -> Option<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return None;
    }
    name.push(0);
    // The sizing call accepts a null output pointer. The second call gets a
    // buffer of exactly that size, including room for the terminating nul.
    let size = unsafe { GetLongPathNameW(name.as_ptr(), std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut expanded = vec![0; size as usize];
    let written = unsafe { GetLongPathNameW(name.as_ptr(), expanded.as_mut_ptr(), size) };
    (written != 0 && written < size)
        .then(|| PathBuf::from(OsString::from_wide(&expanded[..written as usize])))
}

/// String form of the strict verbatim-prefix conversion, for APIs that require a command line
/// or URI rather than a [`Path`].
pub fn non_verbatim_path_text(path: &str) -> Option<String> {
    for prefix in [r"\\?\UNC\", r"\\??\UNC\", r"\??\UNC\"] {
        if let Some(tail) = strip_ascii_prefix(path, prefix) {
            if is_safe_unc_tail(tail) {
                return Some(format!(r"\\{tail}"));
            }
            return None;
        }
    }

    for prefix in [r"\\?\", r"\\??\", r"\??\"] {
        if let Some(tail) = strip_ascii_prefix(path, prefix) {
            let bytes = tail.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
                && !has_dot_component(tail)
            {
                return Some(tail.to_string());
            }
            return None;
        }
    }

    None
}

/// Plain (non-`\\?\`) paths at least this many UTF-16 units long are passed
/// to raw Win32 calls in extended-length form. Directory APIs refuse plain
/// names from 248 units on and file APIs from 260 (`MAX_PATH`); the Rust
/// standard library already does this for its own `std::fs` calls.
pub const PLAIN_WIN32_PATH_LIMIT: usize = 248;

/// The extended-length (`\\?\`) spelling of an absolute DOS-drive or UNC
/// path, for the argument of a raw Win32 call, or `None` when the plain form
/// is short enough, already names a device namespace, or cannot be spelled
/// literally (a relative path, or one with `.` or `..` components, which
/// Windows would not resolve after the prefix).
pub fn extended_length_path_text(absolute: &str) -> Option<String> {
    let text = absolute.replace('/', "\\");
    if text.encode_utf16().count() < PLAIN_WIN32_PATH_LIMIT {
        return None;
    }
    if [r"\\?\", r"\\.\", r"\??\"]
        .iter()
        .any(|prefix| strip_ascii_prefix(&text, prefix).is_some())
        || has_dot_component(&text)
    {
        return None;
    }
    if let Some(tail) = text.strip_prefix(r"\\") {
        return is_safe_unc_tail(tail).then(|| format!(r"\\?\UNC\{tail}"));
    }
    let bytes = text.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\')
        .then(|| format!(r"\\?\{text}"))
}

/// An absolute Windows path as AFT names it to another program: with one kind
/// of separator, and without the `\\?\` prefix that `canonicalize` adds. A path
/// keeps the prefix where only that spelling is sure to lead to it: a long
/// one, one in a namespace without a plain spelling, and one with a name that
/// Windows would change, such as `folder.`.
pub fn wire_path_text(path: &str) -> String {
    if let Some(plain) = non_verbatim_path_text(path) {
        let same_place = plain.encode_utf16().count() < PLAIN_WIN32_PATH_LIMIT
            && !plain.contains('/')
            && windows_consent_path_text(&plain).is_some();
        return if same_place { plain } else { path.to_owned() };
    }
    if path.starts_with(r"\\?\") {
        return path.to_owned();
    }
    extended_length_path_text(path).unwrap_or_else(|| path.replace('/', "\\"))
}

/// `path` as the argument of a raw Win32 call (`CreateFileW`,
/// `GetVolumePathNameW` and the like), in extended-length form when its plain
/// form is too long for them. Use it only for the call: never store or return
/// this form, because callers compare and key paths by the form they gave.
#[cfg(windows)]
pub(crate) fn win32_call_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::os::windows::ffi::OsStrExt;
    if path.as_os_str().encode_wide().count() < PLAIN_WIN32_PATH_LIMIT {
        return std::borrow::Cow::Borrowed(path);
    }
    std::path::absolute(path)
        .ok()
        .and_then(|absolute| absolute.to_str().and_then(extended_length_path_text))
        .map_or(std::borrow::Cow::Borrowed(path), |text| {
            std::borrow::Cow::Owned(PathBuf::from(text))
        })
}

fn is_safe_unc_tail(tail: &str) -> bool {
    let mut components = tail.split(['\\', '/']);
    components.next().is_some_and(|server| !server.is_empty())
        && components.next().is_some_and(|share| !share.is_empty())
        && !has_dot_component(tail)
}

fn has_dot_component(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|component| matches!(component, "." | ".."))
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{non_verbatim_path_text, normalize_windows_path};
    use std::path::{Path, PathBuf};

    #[test]
    fn converts_only_valid_dos_and_unc_verbatim_paths() {
        assert_eq!(
            non_verbatim_path_text(r"\\?\C:\cache\server.cmd"),
            Some(r"C:\cache\server.cmd".to_string())
        );
        assert_eq!(
            non_verbatim_path_text(r"\\?\unc\host\share\server.cmd"),
            Some(r"\\host\share\server.cmd".to_string())
        );
        assert_eq!(
            normalize_windows_path(Path::new(r"\\??\d:\repo")),
            PathBuf::from(r"D:\repo")
        );
    }

    #[test]
    fn permission_questions_get_one_spelling_per_windows_path() {
        use super::windows_consent_path_text as wire;

        for (path, expected) in [
            (r"C:\Users\zoe\report.txt", r"C:\Users\zoe\report.txt"),
            (r"c:\Users\ZOE\Report.TXT", r"C:\Users\ZOE\Report.TXT"),
            ("c:/Users/zoe/", r"C:\Users\zoe"),
            (r"C:\work\.\a\..\\b\", r"C:\work\b"),
            (r"C:\..\b", r"C:\b"),
            (r"C:\", r"C:\"),
            (r"\\?\c:\", r"C:\"),
            (r"\\?\C:\work\.git", r"C:\work\.git"),
            (r"C:\work\...a b", r"C:\work\...a b"),
            (r"\\?\UNC\server\share\a.txt", r"\\server\share\a.txt"),
            (
                r"\\server\share\folder\a.txt",
                r"\\server\share\folder\a.txt",
            ),
            (r"\\server\share\", r"\\server\share"),
            (r"//server/share/..", r"\\server\share"),
            (
                r"\\wsl.localhost\Ubuntu\home\zoe",
                r"\\wsl.localhost\Ubuntu\home\zoe",
            ),
            (r"\\wsl$\Ubuntu\home", r"\\wsl$\Ubuntu\home"),
        ] {
            assert_eq!(wire(path).as_deref(), Some(expected), "{path}");
            assert_eq!(wire(expected).as_deref(), Some(expected), "{path}");
        }
        for path in [
            "",
            "file.txt",
            r"folder\file.txt",
            r"..\file.txt",
            r"\folder\file.txt",
            "/folder/file.txt",
            "C:",
            "C:a",
            r"\\?\C:",
            r"\\?\C:a",
            r"\\server",
            r"\\server\",
            r"\\.\C:\file.txt",
            r"\\.\pipe\name",
            "//./nul",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\a",
            r"\\?\Volume{1234}\a",
            r"\\?\C:\work\..\other",
            r"\\?\C:\work\name.",
            r"\\?\UNC\server",
            r"\\?\UNC\?\C:\a",
            r"C:\work\a.txt:stream",
            r"C:\work\a.txt::$DATA",
            r"C:\a:b\..\c",
            r"\\server\share:x\a",
            r"\\server\share\a:x",
            r"C:\work\.ssh.\id",
            r"C:\work\.ssh \id",
            "C:\\work\\a\0.txt",
            "C:\\work\\a\u{fffd}.txt",
        ] {
            assert_eq!(wire(path), None, "{path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_permission_questions_keep_the_path_unchanged() {
        use std::os::unix::ffi::OsStrExt;
        for path in ["/", "/a/../b//c/", "/a\\b:c. ", "/a\u{fffd}"] {
            let text = super::consent_path_text(Path::new(path));
            assert_eq!(text.as_deref(), Some(path));
        }
        for path in ["", "a/b", r"C:\a", r"\\server\share\a", "/a\0b"] {
            assert_eq!(super::consent_path_text(Path::new(path)), None, "{path:?}");
        }
        let bytes = std::ffi::OsStr::from_bytes(b"/a\xff");
        assert_eq!(super::consent_path_text(Path::new(bytes)), None);
    }

    #[test]
    fn long_paths_get_the_extended_length_form_for_win32_calls() {
        use super::{extended_length_path_text, PLAIN_WIN32_PATH_LIMIT};
        let deep = "a".repeat(PLAIN_WIN32_PATH_LIMIT);
        assert_eq!(
            extended_length_path_text(&format!(r"C:\storage\{deep}")),
            Some(format!(r"\\?\C:\storage\{deep}"))
        );
        assert_eq!(
            extended_length_path_text(&format!("C:/storage/{deep}")),
            Some(format!(r"\\?\C:\storage\{deep}"))
        );
        assert_eq!(
            extended_length_path_text(&format!(r"\\host\share\{deep}")),
            Some(format!(r"\\?\UNC\host\share\{deep}"))
        );
        for unchanged in [
            r"C:\storage\short".to_string(),
            format!(r"\\?\C:\storage\{deep}"),
            format!(r"\\.\pipe\{deep}"),
            format!(r"C:\storage\..\{deep}"),
            format!(r"storage\{deep}"),
            format!(r"\\{deep}"),
        ] {
            assert_eq!(extended_length_path_text(&unchanged), None, "{unchanged}");
        }
    }

    #[test]
    fn paths_for_other_programs_lose_the_prefix_only_where_it_is_safe() {
        let long = format!(r"\\?\C:\{}", "folder\\".repeat(40));
        for (path, expected) in [
            (r"\\?\C:\Users\Ana\shop", r"C:\Users\Ana\shop"),
            (r"C:\Users\Ana\shop", r"C:\Users\Ana\shop"),
            ("D:/Büro shop/src", r"D:\Büro shop\src"),
            (r"\\?\UNC\nas\builds\shop", r"\\nas\builds\shop"),
            (r"\\nas\builds\shop", r"\\nas\builds\shop"),
            // Win32 would open `C:\shop` for the plain spelling.
            (r"\\?\C:\shop.", r"\\?\C:\shop."),
            (r"\\?\Volume{1}\shop", r"\\?\Volume{1}\shop"),
            (long.as_str(), long.as_str()),
            (&long[4..], long.as_str()),
        ] {
            assert_eq!(super::wire_path_text(path), expected, "{path}");
        }
    }

    #[test]
    fn preserves_unsupported_or_malformed_verbatim_namespaces() {
        for path in [
            r"\\?\Volume{1234}\server.cmd",
            r"\\?\UNC\host",
            r"\\?\UNC\\host\share",
            r"\\??\UNC\\host\share",
            r"\\?\UNC\host\share\..\file",
            r"\\?\C:\repo\..\other",
            r"\\?\C:relative",
            r"\\?\relative",
            r"C:\ordinary\path",
        ] {
            assert_eq!(non_verbatim_path_text(path), None, "{path}");
        }
    }
}

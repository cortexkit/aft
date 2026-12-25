//! Git Bash paths on Windows.
//!
//! Git for Windows runs an MSYS2 bash, which reads `/c/Users/me` as
//! `C:\Users\me`, `/tmp` as the user's temp folder and any other absolute
//! path (`/usr/bin`, `/proj`) under its own install folder. Windows reads
//! none of them that way: `/c/x` has no drive, so joining it to the working
//! folder keeps only that folder's drive (`C:\c\x`). The scan maps such a
//! path the way the shell does before it resolves it; where it can't find
//! the shell's root, the path is unknown.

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

/// Whether the bash tool's commands run in a bash whose reading of paths is
/// known: always, except on Windows without Git for Windows.
pub(super) fn runs_known_bash() -> bool {
    #[cfg(windows)]
    {
        msys_root().is_some()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// The install folder of the bash tool's shell when it is an MSYS2 one
/// (Git for Windows ships MSYS2), found from the bash executable: `bin` or
/// `usr\bin` below the folder that holds `usr\bin\msys-2.0.dll`.
#[cfg(windows)]
fn msys_root() -> Option<std::path::PathBuf> {
    if let Some(root) = LAUNCH_ROOT.with_borrow(Clone::clone) {
        return root;
    }
    static ROOT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let candidates =
            crate::windows_shell::bash_tool_candidates(crate::bash_background::BashShell::Bash);
        root_for_shell(candidates.first())
    })
    .clone()
}

#[cfg(windows)]
thread_local! {
    static LAUNCH_ROOT: std::cell::RefCell<Option<Option<std::path::PathBuf>>> = const { std::cell::RefCell::new(None) };
}

/// A scan for the Windows sandbox must map POSIX paths using the installed
/// shell it will actually launch. A shell with no MSYS root must not inherit
/// a different shell's root.
#[cfg(windows)]
pub(super) fn with_launch_shell<T>(
    shell: Option<&crate::windows_shell::WindowsShell>,
    scan: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Option<std::path::PathBuf>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LAUNCH_ROOT.replace(self.0.take());
        }
    }
    let _restore = Restore(LAUNCH_ROOT.replace(Some(root_for_shell(shell))));
    scan()
}

#[cfg(any(windows, test))]
fn root_for_shell(
    shell: Option<&crate::windows_shell::WindowsShell>,
) -> Option<std::path::PathBuf> {
    let crate::windows_shell::WindowsShell::Posix(bash) = shell? else {
        return None;
    };
    bash.ancestors()
        .skip(1)
        .take(3)
        .find(|root| root.join("usr").join("bin").join("msys-2.0.dll").is_file())
        .map(Path::to_path_buf)
}

/// How an MSYS2 shell whose install folder is `root` (`None`: unknown) and
/// whose temp folder is `temp` reads the absolute path `text`.
#[cfg(any(windows, test))]
pub(super) fn map(text: &str, root: Option<&Path>, temp: &Path) -> Native {
    let Some(rest) = text.strip_prefix('/') else {
        return Native::Same;
    };
    // `/proc` and `/dev/fd` are the shell's own folders and descriptors, as
    // on Linux (`/proc/self/cwd`, `/dev/fd/3`), which no Windows path
    // names; a path that passes through one, even before a `..`, is
    // unknown. Extra leading separators and `\` (which MSYS2 also reads as
    // a separator) don't hide one.
    if through_per_process(rest) {
        return Native::Unknown;
    }
    // `//server/share` is a network path in both.
    if rest.starts_with(['/', '\\']) {
        return Native::Same;
    }
    // MSYS2 folds `.`, `..` and repeated slashes against its own root
    // before it maps the first name: `/c/../w` is `/w`, drive `W:`.
    let mut names: Vec<&str> = Vec::new();
    for name in rest.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            name => names.push(name),
        }
    }
    let rest = names.join("/");
    let rest = rest.as_str();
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

/// Whether the names below the root, read in turn with `.`, `..` and
/// repeated separators folded, ever start with `proc` or `dev/fd`, in any
/// letter case.
#[cfg(any(windows, test))]
fn through_per_process(rest: &str) -> bool {
    let mut names: Vec<&str> = Vec::new();
    for name in rest.split(['/', '\\']) {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            name => names.push(name),
        }
        if per_process(&names) {
            return true;
        }
    }
    false
}

/// Whether the names below the root start with `proc` or `dev/fd`, in any
/// letter case.
#[cfg(any(windows, test))]
fn per_process(names: &[&str]) -> bool {
    match names {
        [first, ..] if first.eq_ignore_ascii_case("proc") => true,
        [first, second, ..] => {
            first.eq_ignore_ascii_case("dev") && second.eq_ignore_ascii_case("fd")
        }
        _ => false,
    }
}

/// Whether `path` (absolute, as joined, before `..` is folded) climbs above
/// its root with `..`. Windows stays at a drive's root (`C:\..` is `C:\`),
/// but Git Bash reads `/c/..` as its own root folder, where `c` or any other
/// first name maps to a drive again, so on Windows such a path is unknown.
pub(super) fn leaves_root(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    climbs_above_root(path)
}

/// `relative` joined to the folder `cwd`. On Windows a `\\?\C:\` folder
/// (the scan's working folder comes from `canonicalize`) loses that prefix
/// first: Rust folds `.` and `..` in a path pushed onto such a folder, as
/// text, which would hide a junction that `..` climbs out of (see
/// [`readings_differ`]).
pub(super) fn join(cwd: &Path, relative: &Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let text = cwd.to_string_lossy();
        if let Some(rest) = text
            .strip_prefix(r"\\?\")
            .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        {
            return Path::new(rest).join(relative);
        }
    }
    cwd.join(relative)
}

/// Whether Windows and Git Bash may open `path` (absolute, as joined) at
/// different places. Windows folds `..` against the text before it opens
/// a path (`jout\..\w` is the `w` next to `jout`), and so does the scan's
/// first lookup, while Git Bash follows a junction or symlink before it
/// applies `..` (the `w` next to the folder `jout` leads to). Where the two
/// readings differ, which one a command gets depends on the program, so
/// the path is unknown. Always false on other systems.
pub(super) fn readings_differ(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use super::path_resolution::{resolve, same_path};
        use crate::windows_path::normalize_windows_path;
        // One separator, so a `..` after a `/` is a component, and no `\\?\`
        // prefix (the scan's working folder has one), below which Windows
        // reads `/` as part of a name and `..` as written.
        let text = path.to_string_lossy().replace('/', "\\");
        let path = match text.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => std::path::PathBuf::from(rest),
            _ => std::path::PathBuf::from(&text),
        };
        if !path.is_absolute()
            || !path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return false;
        }
        match (
            resolve(&path, false),
            resolve(&super::normalize_path(&path), false),
        ) {
            (Some(physical), Some(lexical)) => !same_path(
                &normalize_windows_path(&physical),
                &normalize_windows_path(&lexical),
            ),
            (None, None) => false,
            _ => true,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn climbs_above_root(path: &Path) -> bool {
    use std::path::Component;
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth == 0 => return true,
            Component::ParentDir => depth -= 1,
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn mxc_path_mapping_uses_the_selected_git_installation() {
        use crate::windows_shell::WindowsShell;

        let fixture = tempfile::tempdir().unwrap();
        let installed = |name| {
            let root = fixture.path().join(name);
            let runtime = root.join("usr/bin");
            std::fs::create_dir_all(&runtime).unwrap();
            std::fs::write(runtime.join("msys-2.0.dll"), []).unwrap();
            WindowsShell::Posix(root.join("bin/bash.exe"))
        };
        let host_shell = installed("host-git");
        let mxc_shell = installed("mxc-git");
        assert_eq!(
            super::root_for_shell(Some(&host_shell)),
            Some(fixture.path().join("host-git"))
        );
        assert_eq!(
            super::root_for_shell(Some(&mxc_shell)),
            Some(fixture.path().join("mxc-git"))
        );
        assert_eq!(super::root_for_shell(Some(&WindowsShell::Pwsh)), None);

        #[cfg(windows)]
        super::with_launch_shell(Some(&host_shell), || {
            super::with_launch_shell(Some(&mxc_shell), || {
                assert_eq!(super::msys_root(), Some(fixture.path().join("mxc-git")));
            });
            assert_eq!(super::msys_root(), Some(fixture.path().join("host-git")));
        });
    }

    use super::{climbs_above_root, map, Native};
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
            // `..` folds against the shell's root before the drive is read.
            ("/c/../m/Users/x/w", r"M:\Users\x\w"),
            ("/c/./../m/w", r"M:\w"),
            ("/tmp/../w", r"W:\"),
            ("/c/..", r"C:\Program Files\Git\"),
            ("/./c/x", r"C:\x"),
            ("/dev/../c/x", r"C:\x"),
            ("/c//x", r"C:\x"),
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

    /// Git Bash emulates `/proc` and `/dev/fd` like Linux: a path through
    /// them leads to the shell's own folders and descriptors, and mapping it
    /// below the install folder would name a place that isn't there. `..`
    /// is folded only after the name was passed, so `/dev/fd/../sda` counts.
    #[test]
    fn per_process_folders_are_unknown_before_mapping() {
        let root = Path::new(r"C:\Program Files\Git");
        let temp = Path::new(r"C:\Users\me\AppData\Local\Temp");
        for text in [
            "/proc/self/cwd/.ssh/authorized_keys",
            "/proc",
            "/proc/cygdrive/c/x",
            "/./proc/self/cwd",
            "/PROC/self/cwd",
            "/dev/fd/3/x",
            "/dev/fd",
            "/dev/fd/../sda",
            "/dev/./fd/2x",
            "/c/../proc/self/root",
            "///proc/self/cwd",
            "//proc/self/cwd",
            "/\\proc/self/cwd",
            "/proc\\self\\cwd",
            "/dev\\fd\\3",
            "/c\\..\\proc\\self\\cwd",
        ] {
            assert_eq!(map(text, Some(root), temp), Native::Unknown, "{text}");
            assert_eq!(map(text, None, temp), Native::Unknown, "{text}");
        }
        for (text, expected) in [
            ("/dev/sda", r"C:\Program Files\Git\dev\sda"),
            ("/procs/x", r"C:\Program Files\Git\procs\x"),
            ("/dev/fdx", r"C:\Program Files\Git\dev\fdx"),
        ] {
            assert_eq!(
                map(text, Some(root), temp),
                Native::Mapped(expected.to_owned()),
                "{text}"
            );
        }
    }

    #[test]
    fn climbing_above_the_root_is_seen() {
        assert!(climbs_above_root(Path::new("/../x")));
        assert!(climbs_above_root(Path::new("/a/../../x")));
        assert!(!climbs_above_root(Path::new("/c/../x")));
        assert!(!climbs_above_root(Path::new("/a/b/../x")));
        assert!(!climbs_above_root(Path::new("/a/./x")));
    }

    /// Git Bash follows a junction before `..` (bash wrote
    /// `workspace\other\w` for `jout/../w` on the build server), Windows and
    /// the scan's first lookup fold `..` first (`project\w`).
    #[cfg(windows)]
    #[test]
    fn a_junction_before_dot_dot_is_unknown() {
        use crate::bash_permissions::review_twenty_four_tests::{reads_inside, unknown_cwd};
        let scratch = std::env::current_dir()
            .unwrap()
            .join("target/bash-review-27-windows");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let base = crate::windows_path::normalize_windows_path(
            &std::fs::canonicalize(temp.path()).unwrap(),
        );
        let project = base.join("workspace").join("project");
        let inner = project.join("sub").join("inner");
        let deep = base.join("workspace").join("other").join("deep");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(project.join("rc"), "").unwrap();
        for (name, target) in [("jout", &deep), ("deep2", &inner)] {
            let status = std::process::Command::new("cmd")
                .arg("/c")
                .arg("mklink")
                .arg("/J")
                .arg(project.join(name))
                .arg(target)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J {name}");
        }
        let joined = super::join(
            &std::fs::canonicalize(&project).unwrap(),
            Path::new("jout/../w"),
        );
        let found = format!(
            "{}: differ={} physical={:?} lexical={:?}",
            joined.display(),
            super::readings_differ(&joined),
            super::super::path_resolution::resolve(&joined, false),
            super::super::path_resolution::resolve(&super::super::normalize_path(&joined), false),
        );
        let scan = |line: &str| {
            crate::bash_permissions::scan::scan_with_project_root(line, &project, &project)
        };
        for line in [
            "echo x > jout/../w",
            "cp rc jout/../",
            "rm -r jout/../deep",
            "echo x > deep2/../../w",
        ] {
            let asks = scan(line);
            assert!(unknown_cwd(&asks), "{line:?}: {asks:?}; {found}");
        }
        // No `..` after the junction: both readings agree.
        let asks = scan("echo x > deep2/w");
        assert!(reads_inside(&asks), "{asks:?}");
    }
}

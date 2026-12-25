//! Links that tests make on every operating system.

use std::io;
use std::path::{Path, PathBuf};

/// Make `link` lead to the folder `target`: a symlink, or on Windows a
/// junction, which needs no special right. A relative target is relative to
/// the folder that holds the link.
pub fn link_dir(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    let (target, link) = (target.as_ref(), link.as_ref());
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    {
        // `mklink` is a command of cmd.exe, which reads neither the `\\?\`
        // spelling nor forward slashes.
        let plain = crate::windows_path::normalize_windows_path;
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(plain(link))
            .arg(plain(&from_link(target, link)))
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("mklink /J failed: {output:?}")))
        }
    }
}

/// Make `link` a symlink to the file `target`. Windows allows it only to an
/// administrator or in developer mode, so a test there can get
/// `PermissionDenied` or the system's "privilege not held".
pub fn link_file(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    let (target, link) = (target.as_ref(), link.as_ref());
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(from_link(target, link), link);
}

#[cfg_attr(unix, allow(dead_code))]
fn from_link(target: &Path, link: &Path) -> PathBuf {
    let folder = link.parent().unwrap_or_else(|| Path::new(""));
    crate::path_identity::lexical_normalize(&folder.join(target))
}

/// `canonicalize` for a test that compares the path with what AFT shows or
/// sends: on Windows without the `\\?\` prefix that `canonicalize` adds.
pub trait RealPath {
    fn real_path(&self) -> io::Result<PathBuf>;
}

impl RealPath for Path {
    fn real_path(&self) -> io::Result<PathBuf> {
        let path = std::fs::canonicalize(self)?;
        #[cfg(windows)]
        let path = crate::windows_path::normalize_windows_path(&path);
        Ok(path)
    }
}

/// `path` with this system's separator between all names.
pub fn native(path: &Path) -> String {
    path.components().collect::<PathBuf>().display().to_string()
}

/// `path` as a word of a bash command: a backslash there is an escape.
pub fn bash_word(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

/// A folder for temporary folders that is neither below the home folder nor
/// the system's usual temporary folder.
pub fn outside_home() -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from("/var/tmp");
    #[cfg(windows)]
    return PathBuf::from(std::env::var_os("ProgramData").expect("ProgramData is set"));
}

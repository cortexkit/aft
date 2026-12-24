//! Other names under which the system finds the same file, which following
//! the links of a path does not turn back into the usual name.
//!
//! macOS shows the data volume twice: `/Users/me` is also
//! `/System/Volumes/Data/Users/me`, and `realpath` keeps either name. It also
//! opens `/.nofollow/Users/me`. A path compared with a list of protected
//! files must use one name, so [`fold`] gives the usual one. Some names can't
//! be turned back, such as a file's number under `/.vol` on macOS or a share
//! of this computer on Windows; [`unknown_place`] tells them, so that a check
//! can refuse them.

use std::path::{Path, PathBuf};

/// `path`, whose links are already followed, under its usual name. It stays
/// as written unless the usual name leads to the same file on disk.
#[cfg(target_os = "macos")]
pub fn fold(path: PathBuf) -> PathBuf {
    let mut path = path;
    while let Some(usual) = ["/System/Volumes/Data", "/.nofollow"]
        .iter()
        .find_map(|alias| usual_name(&path, Path::new(alias), Path::new("/")))
    {
        path = usual;
    }
    path
}

#[cfg(not(target_os = "macos"))]
pub fn fold(path: PathBuf) -> PathBuf {
    path
}

/// `path` below `alias` as a path below `root`, when both lead to the same
/// file or, for a path that doesn't exist yet, when its nearest existing
/// folder below `alias` does. A folder that only the volume itself shows
/// has no usual name.
#[cfg(target_os = "macos")]
fn usual_name(path: &Path, alias: &Path, root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    if !crate::path_resolution::path_starts_with(path, alias, true) {
        return None;
    }
    let below: PathBuf = path.components().skip(alias.components().count()).collect();
    let same = below
        .ancestors()
        .filter(|part| !part.as_os_str().is_empty())
        .find_map(|part| {
            let here = std::fs::symlink_metadata(alias.join(part)).ok()?;
            let usual = std::fs::symlink_metadata(root.join(part));
            Some(usual.is_ok_and(|usual| (usual.dev(), usual.ino()) == (here.dev(), here.ino())))
        });
    (same == Some(true)).then(|| root.join(below))
}

/// Whether `path`, with its links followed as far as they can be, still names
/// a file by something other than its place, so that no comparison with
/// protected folders can tell what it is.
pub fn unknown_place(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    return names_by_number(path);
    #[cfg(windows)]
    return local_share_or_device(
        &path.to_string_lossy(),
        crate::environment::non_empty_var("COMPUTERNAME").as_deref(),
    );
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        false
    }
}

/// The name for which [`unknown_place`] holds that `path`, as written, runs
/// through, also after a link on the way. A later `..` leads out of the file
/// that has the number, not out of the folder `/.vol`, so this must be asked
/// before the path is shortened.
pub fn unknown_place_on_the_way(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use crate::path_resolution::{reaches_own_process, resolve_with_created, Created};

        // The walk below stops at a folder of each process as well.
        if reaches_own_process(path) {
            return None;
        }
        for name in [".vol", ".resolve"] {
            for root in ["/", "/.nofollow", "/System/Volumes/Data"] {
                let place = Path::new(root).join(name);
                let regions = [(place, true)];
                if matches!(resolve_with_created(path, &[], &regions), Created::Unknown) {
                    return Some(Path::new("/").join(name));
                }
            }
        }
    }
    let _ = path;
    None
}

/// `/.vol/<volume>/<file number>`, and `/.resolve/<options>/<path>`, which
/// `realpath` can't follow.
#[cfg(target_os = "macos")]
fn names_by_number(path: &Path) -> bool {
    [".vol", ".resolve"].iter().any(|name| {
        crate::path_resolution::path_starts_with(path, &Path::new("/").join(name), true)
    })
}

/// Whether a Windows path reaches this computer through its own network name
/// (`\\localhost\C$`), or names a device other than a plain drive
/// (`\\.\C:`, `\\?\GLOBALROOT\...`).
#[cfg(any(windows, test))]
fn local_share_or_device(path: &str, computer: Option<&str>) -> bool {
    let path = path.replace('/', "\\");
    let device = [r"\\?\", r"\??\", r"\\??\"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix));
    let server = if let Some(device) = device {
        let mut names = device.split('\\');
        let name = names.next().unwrap_or_default();
        if matches!(name.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic()) {
            return false;
        }
        if !name.eq_ignore_ascii_case("UNC") {
            return true;
        }
        names.next().unwrap_or_default()
    } else if let Some(share) = path.strip_prefix(r"\\") {
        share.split('\\').next().unwrap_or_default()
    } else {
        return false;
    };
    if matches!(server, "." | "?") {
        return true;
    }
    // Windows serves the files of its Linux systems under these names. They
    // are another system's files, even on a computer called "WSL".
    if ["wsl$", "wsl.localhost"]
        .iter()
        .any(|wsl| server.eq_ignore_ascii_case(wsl))
    {
        return false;
    }
    // `server@SSL@port` names the same server for a WebDAV share.
    let server = server.split('@').next().unwrap_or_default();
    let server = server.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(address) = server.parse::<std::net::Ipv4Addr>() {
        return address.is_loopback() || address.is_unspecified();
    }
    if server.ends_with("--1.ipv6-literal.net") {
        return true;
    }
    let host = server.split('.').next().unwrap_or_default();
    // The computer name Windows keeps is cut after 15 letters.
    let cut: String = host.chars().take(15).collect();
    host == "localhost" || computer.is_some_and(|computer| computer.eq_ignore_ascii_case(&cut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names_of_this_computer_and_devices_have_no_known_place() {
        for path in [
            r"\\localhost\C$\Users\me\.netrc",
            r"\\LOCALHOST\c$\x",
            r"\\localhost.\c$\x",
            "//localhost/c$/x",
            r"\\localhost@SSL\DavWWWRoot\x",
            r"\\127.0.0.1\C$\x",
            r"\\127.1.2.3\C$\x",
            r"\\0--1.ipv6-literal.net\C$\x",
            r"\\?\UNC\localhost\C$\x",
            r"\\?\unc\127.0.0.1\C$\x",
            r"\\my-pc\Users\x",
            r"\\MY-PC.example.com\Users\x",
            r"\\.\C:\x",
            r"\\.\PhysicalDrive0",
            "//./C:/x",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\x",
            r"\\?\Volume{12345678-0000-0000-0000-100000000000}\x",
            r"\??\GLOBALROOT\x",
        ] {
            assert!(local_share_or_device(path, Some("MY-PC")), "{path}");
        }
        for path in [
            r"C:\Users\me\notes",
            r"\\?\C:\Users\me\notes",
            r"\\server\share\x",
            r"\\?\UNC\server\share\x",
            r"\\my-pc-2\share\x",
            r"\\10.0.0.2\share\x",
            r"C:\localhost\x",
            r"notes\localhost",
            "/c/Users/me",
        ] {
            assert!(!local_share_or_device(path, Some("MY-PC")), "{path}");
        }
        for path in [
            r"\\wsl.localhost\Ubuntu\home\me",
            r"\\wsl$\Ubuntu\home\me",
            r"\\?\UNC\WSL.LOCALHOST\Ubuntu\home\me",
        ] {
            assert!(!local_share_or_device(path, Some("WSL")), "{path}");
        }
        assert!(local_share_or_device(r"\\wsl\share\x", Some("WSL")));
        assert!(local_share_or_device(
            r"\\a-computer-with-a-long-name\c$\x",
            Some("A-COMPUTER-WITH")
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_path_through_the_data_volume_gets_its_usual_name() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        std::fs::write(folder.join("key"), "fixture").unwrap();
        let below = folder.strip_prefix("/").unwrap();
        for alias in ["/System/Volumes/Data", "/system/volumes/data", "/.nofollow"] {
            let through = Path::new(alias).join(below);
            // Older systems have no `/.nofollow`.
            if alias == "/.nofollow" && !through.exists() {
                continue;
            }
            assert!(through.join("key").exists(), "{alias}");
            for name in ["key", "new", "new/deeper"] {
                assert_eq!(
                    fold(through.join(name)),
                    folder.join(name),
                    "{alias} {name}"
                );
                assert_eq!(
                    crate::policy_path::policy_path(&through.join(name)),
                    folder.join(name),
                    "{alias} {name}"
                );
                assert_eq!(
                    crate::path_resolution::resolve(&through.join(name), false).unwrap(),
                    folder.join(name),
                    "{alias} {name}"
                );
            }
        }
        // The volume's own top folder and names it alone holds keep theirs.
        for path in [
            "/System/Volumes/Data",
            "/System/Volumes/Data/no-such-folder/x",
            "/System/Volumes/Database/x",
        ] {
            assert_eq!(fold(path.into()), Path::new(path));
        }
        assert_eq!(fold(folder.clone()), folder);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_file_number_has_no_known_place() {
        use std::os::unix::fs::MetadataExt;

        let file = tempfile::NamedTempFile::new().unwrap();
        let metadata = file.path().metadata().unwrap();
        let numbered = format!("/.vol/{}/{}", metadata.dev(), metadata.ino());
        assert!(Path::new(&numbered).exists());
        assert!(unknown_place(Path::new(&numbered)));
        assert!(unknown_place(&crate::policy_path::policy_path(Path::new(
            &numbered
        ))));
        assert!(!unknown_place(file.path()));
        assert!(!unknown_place(Path::new("/.volume")));

        let folder = tempfile::tempdir().unwrap();
        let link = folder.path().join("link");
        std::os::unix::fs::symlink(&numbered, &link).unwrap();
        for path in [
            format!("{numbered}/../../.npmrc"),
            "/.resolve/1/Users".into(),
            "/usr/../.RESOLVE/1/Users".into(),
            format!("{}/../x", link.display()),
        ] {
            assert!(
                unknown_place_on_the_way(Path::new(&path)).is_some_and(|name| unknown_place(&name)),
                "{path}"
            );
        }
        for path in ["/.volume/x", "/Users/.vol", "/proc/self/cwd", "/"] {
            assert_eq!(unknown_place_on_the_way(Path::new(path)), None, "{path}");
        }
        assert_eq!(unknown_place_on_the_way(file.path()), None);
    }
}

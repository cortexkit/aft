use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use std::{
    ffi::{CStr, CString, OsStr},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
};

#[derive(Debug, Clone)]
pub struct IntendedReadGrant {
    pub path: PathBuf,
    pub force_children: bool,
    pub mandatory: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedReadChild {
    pub path: PathBuf,
    pub is_dir: bool,
}

pub trait ReadDirectoryLister {
    fn children(&mut self, parent: &Path) -> std::io::Result<Vec<ListedReadChild>>;
}

pub fn split_read_grants_with_inventory(
    intended: &[IntendedReadGrant],
    denies: &[PathBuf],
    lister: &mut impl ReadDirectoryLister,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let (paths, listed) = split(intended, denies, lister, false)?;
    validate_final_read_rules(&paths, denies)?;
    Ok((paths, listed))
}

/// Preserve a broad grant on a branch that cannot be enumerated. The caller
/// must report any denies that still overlap a resulting read grant.
pub fn split_root_read_grants(
    denies: &[PathBuf],
    lister: &mut impl ReadDirectoryLister,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    split(
        &[IntendedReadGrant {
            path: PathBuf::from("/"),
            force_children: false,
            mandatory: false,
        }],
        denies,
        lister,
        true,
    )
}

fn split(
    intended: &[IntendedReadGrant],
    denies: &[PathBuf],
    lister: &mut impl ReadDirectoryLister,
    preserve_unsplit_reads: bool,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let mut emitted = BTreeMap::new();
    for grant in intended {
        split_read_grant(
            grant,
            denies,
            lister,
            false,
            preserve_unsplit_reads,
            &mut emitted,
        )?;
    }
    let paths = emitted.keys().cloned().collect::<Vec<_>>();
    let listed = emitted
        .into_iter()
        .filter_map(|(path, listed)| listed.then_some(path))
        .collect();
    Ok((paths, listed))
}

fn split_read_grant(
    grant: &IntendedReadGrant,
    denies: &[PathBuf],
    lister: &mut impl ReadDirectoryLister,
    from_listing: bool,
    preserve_unsplit_reads: bool,
    emitted: &mut BTreeMap<PathBuf, bool>,
) -> Result<(), String> {
    if let Some(deny) = denies
        .iter()
        .find(|deny| grant.path == **deny || grant.path.starts_with(deny))
    {
        if grant.mandatory {
            return Err(format!(
                "sandbox_unavailable: mandatory read root {} is denied by {}",
                grant.path.display(),
                deny.display()
            ));
        }
        return Ok(());
    }

    let emit = |emitted: &mut BTreeMap<PathBuf, bool>| {
        emitted
            .entry(grant.path.clone())
            .and_modify(|listed| *listed &= from_listing)
            .or_insert(from_listing);
    };
    let contains_deny = denies.iter().any(|deny| deny.starts_with(&grant.path));
    if !grant.force_children && !contains_deny {
        emit(emitted);
        return Ok(());
    }

    let children = match lister.children(&grant.path) {
        Ok(children) => children,
        Err(error) if from_listing && error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) if preserve_unsplit_reads => {
            emit(emitted);
            return Ok(());
        }
        Err(error) => {
            return Err(format!(
                "sandbox_unavailable: cannot split read root {}: {error}",
                grant.path.display()
            ))
        }
    };
    for child in children {
        // An exact denied file is simply omitted by the recursive call. Only a
        // strict descendant deny would require traversing this child as a directory.
        let child_contains_deny = denies
            .iter()
            .any(|deny| deny != &child.path && deny.starts_with(&child.path));
        if child_contains_deny && !child.is_dir {
            if preserve_unsplit_reads {
                // A file cannot contain a denied descendant. Leave it ungranted
                // rather than give a directory access if the entry changes.
                continue;
            }
            return Err(format!(
                "sandbox_unavailable: deny chain crosses non-directory path {}",
                child.path.display()
            ));
        }
        split_read_grant(
            &IntendedReadGrant {
                path: child.path,
                force_children: false,
                mandatory: false,
            },
            denies,
            lister,
            true,
            preserve_unsplit_reads,
            emitted,
        )?;
    }
    Ok(())
}

pub fn validate_final_read_rules(read_allow: &[PathBuf], denies: &[PathBuf]) -> Result<(), String> {
    for grant in read_allow {
        for deny in denies {
            if paths_overlap(grant, deny) {
                return Err(format!(
                    "sandbox_unavailable: final read grant {} overlaps denied path {}",
                    grant.display(),
                    deny.display()
                ));
            }
        }
    }
    Ok(())
}

pub fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

#[cfg(target_os = "linux")]
pub struct SecureReadDirectoryLister;

#[cfg(target_os = "linux")]
impl ReadDirectoryLister for SecureReadDirectoryLister {
    fn children(&mut self, parent: &Path) -> std::io::Result<Vec<ListedReadChild>> {
        let parent_fd = open_absolute_no_symlinks(parent, true)?;
        let readable_fd =
            open_directory_for_enumeration(parent_fd.as_raw_fd()).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!(
                        "failed to open directory for enumeration {}: {error}",
                        parent.display()
                    ),
                )
            })?;
        let duplicate = unsafe { libc::dup(readable_fd.as_raw_fd()) };
        if duplicate < 0 {
            let error = std::io::Error::last_os_error();
            let parent = parent.display();
            return Err(std::io::Error::new(
                error.kind(),
                format!("failed to duplicate directory fd for {parent}: {error}"),
            ));
        }
        let directory = unsafe { libc::fdopendir(duplicate) };
        if directory.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(duplicate) };
            return Err(std::io::Error::new(
                error.kind(),
                format!(
                    "failed to enumerate directory {}: {error}",
                    parent.display()
                ),
            ));
        }

        let result = (|| {
            let mut children = Vec::new();
            loop {
                unsafe { *libc::__errno_location() = 0 };
                let entry = unsafe { libc::readdir(directory) };
                if entry.is_null() {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(0) {
                        break;
                    }
                    return Err(std::io::Error::new(
                        error.kind(),
                        format!("failed while enumerating {}: {error}", parent.display()),
                    ));
                }
                // Like std, use a byte offset because readdir entries may be unaligned.
                let offset = std::mem::offset_of!(libc::dirent, d_name);
                let name = unsafe { CStr::from_ptr(entry.cast::<u8>().add(offset).cast()) };
                let name = name.to_bytes();
                if name == b"." || name == b".." {
                    continue;
                }
                let name = OsStr::from_bytes(name);
                let diagnostic_path = parent.join(name);
                let diagnostic = match std::fs::symlink_metadata(&diagnostic_path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(std::io::Error::new(
                            error.kind(),
                            format!(
                                "directory entry changed while inspecting {}: {error}",
                                diagnostic_path.display()
                            ),
                        ))
                    }
                };
                if diagnostic.file_type().is_symlink() {
                    continue;
                }

                let child_fd = match open_child_no_symlinks(parent_fd.as_raw_fd(), name) {
                    Ok(fd) => fd,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(std::io::Error::new(
                            error.kind(),
                            format!(
                                "directory entry changed while opening {}: {error}",
                                diagnostic_path.display()
                            ),
                        ))
                    }
                };
                let metadata = fstat_fd(&child_fd).map_err(|error| {
                    std::io::Error::new(
                        error.kind(),
                        format!(
                            "failed to inspect opened directory entry {}: {error}",
                            diagnostic_path.display()
                        ),
                    )
                })?;
                if metadata.st_mode & libc::S_IFMT == libc::S_IFLNK {
                    continue;
                }
                children.push(ListedReadChild {
                    path: diagnostic_path,
                    is_dir: metadata.st_mode & libc::S_IFMT == libc::S_IFDIR,
                });
            }
            children.sort_unstable_by(|left, right| left.path.cmp(&right.path));
            Ok(children)
        })();
        unsafe { libc::closedir(directory) };
        result
    }
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

#[cfg(target_os = "linux")]
const RESOLVE_NO_SYMLINKS: u64 = 0x04;

#[cfg(target_os = "linux")]
const RESOLVE_BENEATH: u64 = 0x08;

#[cfg(target_os = "linux")]
fn open_absolute_no_symlinks(path: &Path, directory: bool) -> std::io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(std::io::Error::other(format!(
            "path is not absolute: {}",
            path.display()
        )));
    }
    let root = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root < 0 {
        let error = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            error.kind(),
            format!("failed to open filesystem root: {}", error),
        ));
    }
    let root = unsafe { OwnedFd::from_raw_fd(root) };
    let components = normalized_relative_components(path).map_err(std::io::Error::other)?;
    if components.is_empty() {
        return Ok(root);
    }

    let relative = components
        .iter()
        .fold(PathBuf::new(), |path, component| path.join(component));
    let relative = CString::new(relative.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other(format!("path contains NUL: {}", path.display())))?;
    let flags = libc::O_PATH | libc::O_CLOEXEC | if directory { libc::O_DIRECTORY } else { 0 };
    let how = OpenHow {
        flags: flags as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    let opened = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            relative.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        ) as libc::c_int
    };
    if opened >= 0 {
        return Ok(unsafe { OwnedFd::from_raw_fd(opened) });
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOSYS) {
        return Err(std::io::Error::new(
            error.kind(),
            format!("secure open failed for {}: {error}", path.display()),
        ));
    }

    let mut current = root;
    for (index, component) in components.iter().enumerate() {
        let component = CString::new(component.as_bytes())
            .map_err(|_| std::io::Error::other(format!("path contains NUL: {}", path.display())))?;
        let last = index + 1 == components.len();
        let mut flags = libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        if !last || directory {
            flags |= libc::O_DIRECTORY;
        }
        let opened = unsafe { libc::openat(current.as_raw_fd(), component.as_ptr(), flags) };
        if opened < 0 {
            let error = std::io::Error::last_os_error();
            return Err(std::io::Error::new(
                error.kind(),
                format!(
                    "component-wise secure open failed for {}: {}",
                    path.display(),
                    error
                ),
            ));
        }
        let opened = unsafe { OwnedFd::from_raw_fd(opened) };
        let metadata = fstat_fd(&opened).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("failed to inspect {}: {error}", path.display()),
            )
        })?;
        if metadata.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(std::io::Error::other(format!(
                "secure open encountered a symlink: {}",
                path.display()
            )));
        }
        current = opened;
    }
    Ok(current)
}

#[cfg(target_os = "linux")]
fn open_directory_for_enumeration(parent_fd: i32) -> Result<OwnedFd, std::io::Error> {
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    let opened = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent_fd,
            c".".as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        ) as libc::c_int
    };
    if opened >= 0 {
        return Ok(unsafe { OwnedFd::from_raw_fd(opened) });
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOSYS) {
        return Err(error);
    }

    let opened = unsafe {
        libc::openat(
            parent_fd,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if opened < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(opened) })
    }
}

#[cfg(target_os = "linux")]
fn open_child_no_symlinks(parent_fd: i32, name: &OsStr) -> Result<OwnedFd, std::io::Error> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    let opened = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent_fd,
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        ) as libc::c_int
    };
    if opened >= 0 {
        return Ok(unsafe { OwnedFd::from_raw_fd(opened) });
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOSYS) {
        return Err(error);
    }

    let opened = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if opened < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let opened = unsafe { OwnedFd::from_raw_fd(opened) };
    let metadata = fstat_fd(&opened)?;
    if metadata.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok(opened)
}

#[cfg(target_os = "linux")]
fn fstat_fd(fd: &OwnedFd) -> Result<libc::stat, std::io::Error> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd.as_raw_fd(), metadata.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { metadata.assume_init() })
}

#[cfg(target_os = "linux")]
fn normalized_relative_components(path: &Path) -> Result<Vec<&OsStr>, String> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(component) => components.push(component),
            _ => {
                return Err(format!(
                    "path is not normalized for secure open: {}",
                    path.display()
                ));
            }
        }
    }
    Ok(components)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Inventory<'a>(&'a [(&'a str, &'a [(&'a str, bool)])]);

    impl ReadDirectoryLister for Inventory<'_> {
        fn children(&mut self, parent: &Path) -> std::io::Result<Vec<ListedReadChild>> {
            let (_, children) = self
                .0
                .iter()
                .find(|(path, _)| parent == Path::new(path))
                .ok_or(std::io::ErrorKind::PermissionDenied)?;
            Ok(children
                .iter()
                .map(|(name, is_dir)| ListedReadChild {
                    path: parent.join(name),
                    is_dir: *is_dir,
                })
                .collect())
        }
    }

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn landlock_split_root_keeps_non_denied_siblings_and_stops_at_missing_entries() {
        let mut inventory = Inventory(&[
            ("/", &[("home", true), ("usr", true), ("work", true)]),
            ("/home", &[("alice", true), ("bob", true)]),
            (
                "/home/alice",
                &[(".ssh", true), (".config", true), ("notes", false)],
            ),
            (
                "/home/alice/.config",
                &[("credential", false), ("prefs", false), ("token", false)],
            ),
        ]);
        let denies = paths(&[
            "/home/alice/.ssh",
            "/home/alice/.config/credential",
            "/home/alice/.config/token",
            "/home/alice/.config/missing",
            "/home/alice/missing-parent/secret",
        ]);
        let expected = paths(&[
            "/home/alice/.config/prefs",
            "/home/alice/notes",
            "/home/bob",
            "/usr",
            "/work",
        ]);
        let (grants, listed) = split_root_read_grants(&denies, &mut inventory).unwrap();
        assert_eq!(grants, expected);
        assert_eq!(listed, expected);
    }

    #[test]
    fn landlock_split_root_keeps_only_the_failed_branch_broad() {
        let mut inventory = Inventory(&[
            ("/", &[("work", true), ("home", true)]),
            ("/work", &[("secret", false), ("project", true)]),
        ]);
        let denies = paths(&["/home/credential", "/work/secret"]);
        let (grants, listed) = split_root_read_grants(&denies, &mut inventory).unwrap();
        assert_eq!(grants, paths(&["/home", "/work/project"]));
        assert_eq!(listed, grants);
        let strict = IntendedReadGrant {
            path: PathBuf::from("/"),
            force_children: false,
            mandatory: true,
        };
        assert!(
            split_read_grants_with_inventory(&[strict], &denies, &mut inventory)
                .unwrap_err()
                .contains("cannot split read root /home")
        );
    }
}

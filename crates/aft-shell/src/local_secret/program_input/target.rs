use super::super::program_door::{file_identity, FileIdentity};
use super::{ProgramInput, Reason};
use secret_rules::program_place::{program_place, Platform, ProgramFacts, HEAD_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Identity {
    pub(super) file: FileIdentity,
    links: u64,
}

impl Identity {
    pub(super) fn of(meta: &Metadata) -> Self {
        Self {
            file: file_identity(meta),
            links: meta.nlink(),
        }
    }
}

pub struct Opened {
    pub(super) file: File,
    pub(super) identity: Identity,
    pub(super) written: PathBuf,
    pub(super) resolved: PathBuf,
    pub(super) workdir: PathBuf,
    pub(super) sha256: String,
}

impl Opened {
    pub(super) fn inspect(
        input: &ProgramInput,
        workdir: &Path,
        path: &OsStr,
        storage: &Path,
    ) -> Result<Self, Reason> {
        let workdir = workdir
            .canonicalize()
            .map_err(|_| Reason::Refused("not_absolute"))?;
        let written = find(&input.program, &workdir, path, storage)?;
        let resolved = written.canonicalize().map_err(|_| Reason::NotFound)?;
        if shim_program(&resolved, storage) {
            return Err(Reason::Refused("not_a_program"));
        }
        let mut file = open(&resolved).map_err(|_| Reason::Refused("not_a_program"))?;
        let metadata = file.metadata().map_err(|_| Reason::Refused("not_a_file"))?;
        let identity = Identity::of(&metadata);
        let mut head = Vec::new();
        if metadata.is_file() {
            let mut reader = (&mut file).take(HEAD_BYTES as u64);
            reader
                .read_to_end(&mut head)
                .map_err(|_| Reason::Refused("not_a_program"))?;
        }
        let chosen = written.to_str().ok_or(Reason::Unshowable)?;
        let real = resolved.to_str().ok_or(Reason::Unshowable)?;
        program_place(&ProgramFacts {
            platform: if cfg!(target_os = "linux") {
                Platform::Linux
            } else {
                Platform::MacOs
            },
            chosen,
            resolved: real,
            regular_file: metadata.is_file(),
            executable: metadata.mode() & 0o111 != 0,
            raises_rights: metadata.mode() & 0o6000 != 0 || capabilities(&file),
            head: &head,
        })
        .map_err(|error| Reason::Refused(error.code()))?;
        let mut hash = Sha256::new();
        hash.update(&head);
        io::copy(&mut file, &mut hash).map_err(|_| Reason::Refused("not_a_program"))?;
        let opened = Self {
            file,
            identity,
            written,
            resolved,
            workdir,
            sha256: format!("{:x}", hash.finalize()),
        };
        if !opened.unchanged() || !opened.written_matches() {
            return Err(Reason::Stale);
        }
        Ok(opened)
    }

    pub(super) fn unchanged(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|meta| Identity::of(&meta) == self.identity)
    }

    pub(super) fn written_matches(&self) -> bool {
        self.written
            .canonicalize()
            .is_ok_and(|path| path == self.resolved)
            && self
                .written
                .metadata()
                .is_ok_and(|meta| Identity::of(&meta) == self.identity)
    }
}

pub(super) fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(target_os = "linux")]
fn capabilities(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    // Ask only about the opened inode. Any lookup error other than a missing
    // or unsupported attribute leaves the privilege state unverified.
    let result = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"security.capability".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    result >= 0
        || !matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODATA | libc::ENOTSUP)
        )
}

#[cfg(target_os = "macos")]
fn capabilities(_: &File) -> bool {
    false
}

fn shim_program(path: &Path, storage: &Path) -> bool {
    let shared = storage.join(aft_base::gh_shim_paths::SHIMS_DIR_NAME);
    path.parent().is_some_and(|folder| {
        crate::pinned_executable::is_image_shims_dir(folder)
            || folder == shared
            || folder == shared.join("worker")
            || super::super::program_door::is_task_shims(folder)
            || [
                aft_base::gh_shim_paths::GH_SHIMS_DIR_ENV,
                "AFT_WORKER_SHIMS_DIR",
            ]
            .into_iter()
            .filter_map(std::env::var_os)
            .any(|entry| Path::new(&entry) == folder)
    })
}

pub(super) fn find(
    name: &str,
    workdir: &Path,
    path: &OsStr,
    storage: &Path,
) -> Result<PathBuf, Reason> {
    if name.contains('/') {
        if name.starts_with("//") {
            return Err(Reason::Refused("not_absolute"));
        }
        let path = absolute_without_dots(&workdir.join(name)).map_err(|_| Reason::NotFound)?;
        if shim_program(&path, storage) {
            return Err(Reason::Refused("not_a_program"));
        }
        return Ok(path);
    }
    std::env::split_paths(path)
        .filter(|directory| !directory.as_os_str().as_encoded_bytes().starts_with(b"//"))
        .filter_map(|directory| absolute_without_dots(&workdir.join(directory)).ok())
        .map(|directory| directory.join(name))
        .filter(|file| {
            !shim_program(file, storage)
                && file
                    .canonicalize()
                    .is_ok_and(|resolved| !shim_program(&resolved, storage))
        })
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        })
        .ok_or(Reason::NotFound)
}

fn absolute_without_dots(path: &Path) -> io::Result<PathBuf> {
    let mut result = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => result.push(name),
            Component::ParentDir => {
                // `link/..` refers to the linked directory's parent.
                result = result.canonicalize()?;
                result.pop();
            }
            _ => {}
        }
    }
    Ok(result)
}

pub(super) fn postgresql_binary(input: &str) -> Option<PathBuf> {
    let name = Path::new(input).file_name()?.to_str()?;
    let paths = std::fs::read_dir("/usr/lib/postgresql").ok()?;
    let mut real = paths
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let candidate = entry.path().join("bin").join(name);
            let mut file = open(&candidate).ok()?;
            let meta = file.metadata().ok()?;
            let mut head = [0; 4];
            (meta.is_file()
                && meta.mode() & 0o111 != 0
                && file.read_exact(&mut head).is_ok()
                && head == *b"\x7fELF")
                .then_some(candidate)
        })
        .collect::<Vec<_>>();
    real.sort();
    real.pop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn program_input_resolution_keeps_alias_and_skips_aft_shims() {
        let sandbox = tempfile::tempdir().unwrap();
        let workdir = sandbox.path().canonicalize().unwrap();
        let real_dir = workdir.join("bin");
        let shims = workdir.join("startup-image/shims");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        for dir in [&real_dir, &shims] {
            let file = dir.join("reader");
            std::fs::write(&file, b"resolution fixture; never executed").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        symlink(&shims, workdir.join("ahead")).unwrap();
        symlink(&real_dir, workdir.join("alias")).unwrap();
        let path = std::env::join_paths(["ahead", "startup-image/shims", "alias"]).unwrap();
        let expected = workdir.join("alias/reader");
        let found = |name| find(name, &workdir, &path, &workdir);
        assert_eq!(found("reader"), Ok(expected.clone()));
        assert_eq!(found("./alias/reader"), Ok(expected));
        assert_eq!(found("alias/../bin/reader"), Ok(real_dir.join("reader")));
        assert_eq!(found("missing"), Err(Reason::NotFound));
        assert_eq!(
            found("./startup-image/shims/reader"),
            Err(Reason::Refused("not_a_program"))
        );
    }
}

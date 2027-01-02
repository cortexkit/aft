use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::{config::Config, pinned_executable, sandbox_spawn};

/// PATH entries installed by AFT, not inferred from PATH or an environment marker.
pub struct HostPathEntries {
    gh: Option<PathBuf>,
    worker: Option<PathBuf>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rm: Option<PathBuf>,
}

impl HostPathEntries {
    pub fn inject(
        config: &Config,
        storage: &Path,
        worker: bool,
        environment: &mut HashMap<String, String>,
        use_rm_guard: bool,
    ) -> Result<Self, String> {
        let worker_dir = if worker {
            let shims = super::worker_shell::install(storage)?;
            shims.prepend_path(environment)?;
            Some(shims.path().to_path_buf())
        } else {
            None
        };
        super::inject(config, storage, environment, None)?;
        let gh = (crate::gh_shim::automatic::interposed(&config.github)
            || sandbox_spawn::worker_jail_active())
        .then(|| pinned_executable::shims_dir(storage));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let rm = {
            let directory = use_rm_guard
                .then(|| crate::rm_guard::prepare(storage))
                .flatten();
            crate::rm_guard::apply_path(environment, directory.as_deref());
            directory
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = use_rm_guard;
        Ok(Self {
            gh,
            worker: worker_dir,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            rm,
        })
    }

    pub fn needs_protected_image(&self) -> bool {
        self.gh.is_some() || self.worker.is_some()
    }

    pub fn is_empty(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.rm.is_some() {
            return false;
        }
        !self.needs_protected_image()
    }

    pub(crate) fn retained(
        &self,
        storage: &Path,
        task_io: &Path,
        env: &sandbox_spawn::ChildEnvironment,
        image_protected: bool,
        rm_protected: bool,
    ) -> io::Result<Vec<ManagedPathEntry>> {
        if self.needs_protected_image() && !image_protected {
            return Err(unverified());
        }
        let storage = storage.canonicalize()?;
        let legacy = storage.join(super::SHIMS_DIR_NAME);
        let launcher = pinned_executable::task_executable(task_io);
        let retained_shims = task_io
            .join(pinned_executable::TASK_IMAGE_DIR)
            .join("shims");
        let path = env.get(OsStr::new("PATH")).ok_or_else(unverified)?;
        let mut entries = Vec::new();
        if let Some(source) = &self.gh {
            let mut env = BTreeMap::from([("PATH".into(), source.as_os_str().to_owned())]);
            pinned_executable::task_environment(&launcher, &mut env);
            let dir = PathBuf::from(env.remove(OsStr::new("PATH")).ok_or_else(unverified)?);
            if dir != legacy && dir != retained_shims {
                return Err(unverified());
            }
            let retained = dir == retained_shims;
            let mut entry = ManagedPathEntry::capture(dir, &storage, path)?;
            entry.verify_gh(retained.then_some(&launcher))?;
            entries.push(entry);
        }
        if let Some(dir) = &self.worker {
            if *dir != legacy.join("worker") {
                return Err(unverified());
            }
            let entry = ManagedPathEntry::capture(dir.clone(), &storage, path)?;
            entry.verify_worker()?;
            entries.push(entry);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(dir) = self.rm.as_ref().filter(|_| rm_protected) {
            if let Ok(entry) = ManagedPathEntry::capture(dir.clone(), &storage, path) {
                if crate::rm_guard::verified(&storage, dir) {
                    entries.push(entry);
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = rm_protected;
        Ok(entries)
    }
}

fn unverified() -> io::Error {
    io::Error::other("could not verify an AFT-managed PATH entry")
}

pub(crate) struct ManagedPathEntry {
    pub(crate) path: PathBuf,
    identity: (u64, u64),
    pub(crate) launcher: Option<PathBuf>,
}

impl ManagedPathEntry {
    fn capture(path: PathBuf, storage: &Path, search_path: &OsStr) -> io::Result<Self> {
        if !path.starts_with(storage)
            || path.canonicalize()? != path
            || !std::env::split_paths(search_path).any(|p| p.as_os_str() == path.as_os_str())
        {
            return Err(unverified());
        }
        for dir in path.ancestors().take_while(|dir| dir.starts_with(storage)) {
            let meta = dir.symlink_metadata()?;
            if !meta.is_dir() || !owned(&meta) || meta.mode() & 0o022 != 0 {
                return Err(unverified());
            }
        }
        let identity = identity(&path.symlink_metadata()?);
        Ok(Self {
            path,
            identity,
            launcher: None,
        })
    }

    pub(crate) fn same_directory(&self) -> bool {
        self.path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir() && owned(&meta) && identity(&meta) == self.identity)
    }

    fn verify_gh(&mut self, launcher: Option<&PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            match entry.file_name().to_str() {
                Some("gh") => {}
                // Standalone launches put the worker directory under the shared gh shim directory.
                Some("worker") if launcher.is_none() && entry.file_type()?.is_dir() => {}
                _ => return Err(unverified()),
            }
        }
        let path = self.path.join("gh");
        let meta = path.symlink_metadata()?;
        if !owned(&meta) {
            return Err(unverified());
        }
        if meta.is_symlink() {
            let target = path.read_link()?;
            // The installer writes an absolute target verbatim. A different
            // spelling or an intermediate symlink is not the installed target.
            match launcher {
                Some(launcher) if target.as_os_str() == launcher.as_os_str() => {
                    verify_task_launcher(launcher)?;
                    self.launcher = Some(launcher.clone());
                }
                None if target.as_os_str() == pinned_executable::path()?.as_os_str() => {}
                _ => return Err(unverified()),
            }
        } else if !meta.is_file()
            || meta.nlink() != 1
            || meta.len() >= 4096
            || fs::read(path)? != super::refusing_gh_script()
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn verify_worker(&self) -> io::Result<()> {
        let mut count = 0;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if !entry.file_type()?.is_file()
                || !owned(&entry.path().symlink_metadata()?)
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| super::worker_shell::is_refusal_shim(name, &entry.path()))
            {
                return Err(unverified());
            }
            count += 1;
        }
        if count != 2 {
            return Err(unverified());
        }
        Ok(())
    }
}

fn verify_task_launcher(launcher: &Path) -> io::Result<()> {
    let meta = launcher.symlink_metadata()?;
    #[cfg(target_os = "linux")]
    let valid = meta.is_symlink() && launcher.read_link()? == pinned_executable::path()?;
    #[cfg(target_os = "macos")]
    let own_link = meta.is_symlink()
        && launcher
            .parent()
            .zip(launcher.read_link().ok())
            .is_some_and(|(image, target)| pinned_executable::is_task_program(image, &target));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let own_link = false;
    #[cfg(not(target_os = "linux"))]
    let valid = own_link || (meta.is_file() && meta.mode() & 0o022 == 0);
    if !valid || !owned(&meta) {
        return Err(unverified());
    }
    Ok(())
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn owned(meta: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments or preconditions.
    meta.uid() == unsafe { libc::geteuid() }
}

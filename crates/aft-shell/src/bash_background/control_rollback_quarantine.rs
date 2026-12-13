use super::*;

const QUARANTINE: &str = "project-control-quarantine";

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum GitBaseline {
    Absent,
    Directory {
        identity: (u64, u64),
        absent: BTreeSet<PathBuf>,
    },
}

fn controls() -> impl Iterator<Item = PathBuf> {
    project_controls::git_controls(Path::new(""))
        .into_iter()
        .chain([PathBuf::from(project_controls::GIT_INFO)])
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

impl GitBaseline {
    pub(super) fn observe(root: &PinnedDir) -> Option<Self> {
        let name = OsStr::new(project_controls::GIT_ENTRY);
        let baseline = match entry_meta(root, name) {
            Ok(meta) if meta.is_dir() => identity(&meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Self::Absent),
            _ => return None,
        };
        let git = root.open_dir_at(name).ok()?;
        if identity(&entry_meta(&git, OsStr::new(".")).ok()?) != baseline {
            return None;
        }
        // Check the listed names directly, even if the recursive rollback scan
        // later exceeds its budget. An unreadable name is not proof of absence.
        let absent = controls()
            .filter(|path| {
                entry_meta(&git, path.as_os_str())
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            })
            .collect();
        if !git.same_identity(&root.open_dir_at(name).ok()?).ok()? {
            return None;
        }
        Some(Self::Directory {
            identity: baseline,
            absent,
        })
    }

    pub(super) fn settle(
        &self,
        root: &PinnedDir,
        checkout: &Path,
        storage: Option<&Path>,
        changes: &mut Changes,
        mut rename: impl FnMut(&PinnedDir, &OsStr, &PinnedDir, &OsStr) -> io::Result<()>,
    ) {
        let git_path = Path::new(project_controls::GIT_ENTRY);
        let mut candidate =
            |parent: &PinnedDir, relative: &Path, baseline_parent: Option<(u64, u64)>| {
                let absolute = root.path().join(relative);
                if absolute.starts_with(checkout) || checkout.starts_with(&absolute) {
                    return;
                }
                let result = (|| {
                    let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
                    let meta = match entry_meta(parent, name) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                        result => result?,
                    };
                    if (relative == git_path && meta.is_symlink())
                        || baseline_parent.is_some_and(|expected| {
                            !entry_meta(parent, OsStr::new("."))
                                .is_ok_and(|meta| identity(&meta) == expected)
                        })
                    {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    move_entry(
                        root,
                        parent,
                        relative,
                        Stamp::from(&meta),
                        storage,
                        &mut rename,
                    )?;
                    Ok(Some(()))
                })
                .transpose();
                if let Some(result) = result {
                    changes.record(root, relative, result);
                }
            };
        match self {
            Self::Absent => candidate(root, git_path, None),
            Self::Directory { identity, absent } if !absent.is_empty() => {
                match root.open_dir_at(git_path.as_os_str()) {
                    Ok(git) => {
                        for path in controls().filter(|path| absent.contains(path)) {
                            candidate(&git, &git_path.join(path), Some(*identity));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => changes.record(root, git_path, Err(error)),
                }
            }
            Self::Directory { .. } => {}
        }
    }
}

fn move_entry(
    root: &PinnedDir,
    parent: &PinnedDir,
    relative: &Path,
    expected: Stamp,
    storage: Option<&Path>,
    rename: &mut impl FnMut(&PinnedDir, &OsStr, &PinnedDir, &OsStr) -> io::Result<()>,
) -> io::Result<()> {
    let dest = open_quarantine(storage.ok_or(io::ErrorKind::NotFound)?)?;
    let (relative_parent, name) = relative
        .parent()
        .zip(relative.file_name())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut dest_name = name.to_owned();
    dest_name.push(random_temp_name()?);
    if !current_root(&dest)
        || !current_root(root)
        || !parent.same_identity(&open_below(root, relative_parent, false)?)?
        || Stamp::from(&entry_meta(parent, name)?) != expected
    {
        return Err(io::ErrorKind::Interrupted.into());
    }
    // Keep the entire entry in one rename. A cross-device copy followed by
    // removal could lose edits made during the copy, so leave the source alone.
    rename(parent, name, &dest, &dest_name)
}

fn open_quarantine(storage: &Path) -> io::Result<PinnedDir> {
    // Quarantine must outlive the background task's history and its cleanup.
    let dir = open_root(storage)?;
    let name = OsStr::new(QUARANTINE);
    let quarantine = match dir.create_dir_at(name) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => dir.open_dir_at(name)?,
        result => result?,
    };
    let meta = entry_meta(&quarantine, OsStr::new("."))?;
    if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(quarantine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_control_rollback_refuses_a_git_parent_redirected_after_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let approved = temp.path().join("approved");
        let storage = temp.path().join("storage");
        let outside = temp.path().join("outside");
        let relative = Path::new(".git/config");
        for dir in [approved.join(".git"), storage.clone(), outside.clone()] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(approved.join(relative), b"new control").unwrap();
        fs::write(outside.join("config"), b"leave alone").unwrap();
        let root = open_root(&approved).unwrap();
        let parent = root.open_dir_at(OsStr::new(".git")).unwrap();
        let expected = Stamp::from(&entry_meta(&parent, OsStr::new("config")).unwrap());

        let displaced = temp.path().join("displaced");
        fs::rename(approved.join(".git"), &displaced).unwrap();
        std::os::unix::fs::symlink(&outside, approved.join(".git")).unwrap();
        assert!(move_entry(
            &root,
            &parent,
            relative,
            expected,
            Some(&storage),
            &mut |_, _, _, _| panic!("a redirected source must not reach rename"),
        )
        .is_err());
        assert_eq!(fs::read(displaced.join("config")).unwrap(), b"new control");
        assert_eq!(fs::read(outside.join("config")).unwrap(), b"leave alone");
    }

    #[test]
    fn project_control_rollback_keeps_the_source_on_cross_device_rename() {
        let temp = tempfile::tempdir().unwrap();
        let approved = temp.path().join("approved");
        let checkout = temp.path().join("checkout");
        let storage = temp.path().join("storage");
        for dir in [&approved, &checkout, &storage] {
            fs::create_dir(dir).unwrap();
        }
        let root = open_root(&approved).unwrap();
        let before = GitBaseline::observe(&root).unwrap();
        let git = approved.join(".git");
        fs::create_dir(&git).unwrap();
        fs::write(git.join("config"), b"new control").unwrap();
        let mut changes = Changes::default();
        let mut attempted = false;
        before.settle(
            &root,
            &checkout,
            Some(&storage),
            &mut changes,
            |_, name, _, _| {
                assert_eq!(name, ".git");
                attempted = true;
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            },
        );
        assert!(attempted);
        assert!(changes.undone.is_empty());
        assert_eq!(changes.unrestored, BTreeSet::from([git.clone()]));
        assert_eq!(fs::read(git.join("config")).unwrap(), b"new control");
        assert!(fs::read_dir(storage.join(QUARANTINE))
            .unwrap()
            .next()
            .is_none());
    }
}

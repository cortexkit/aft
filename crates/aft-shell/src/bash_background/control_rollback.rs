//! Restore checkout controls after a local Linux worker command. The before/after
//! comparison cannot attribute writes by another process while the worker runs.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, Metadata, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use crate::access_policy::project_controls::{self, MAX_CONTROL_DEPTH, MAX_CONTROL_ENTRIES};
use crate::pinned_dir::{os_cstring, random_temp_name, PinnedDir};
use crate::sandbox_spawn::SpawnPlan;

const COPY_LIMIT: usize = 256 * 1024;
// Do not hash an unbounded input: a protected entry can be a huge sparse file.
const HASH_BUDGET: u64 = 64 * 1024 * 1024;

pub(super) struct Capture {
    roots: Vec<Root>,
    archive: Option<File>,
    project: PathBuf,
}

struct Root {
    path: PathBuf,
    before: io::Result<(PinnedDir, Scan)>,
}

#[derive(Default)]
struct Scan {
    entries: BTreeMap<PathBuf, Entry>,
    unverified: BTreeSet<PathBuf>,
    targets: BTreeSet<PathBuf>,
    capped: bool,
}

struct Entry {
    state: State,
    stamp: Stamp,
    copy: Option<(u64, usize)>,
}

#[derive(PartialEq, Eq)]
enum State {
    Dir,
    File(blake3::Hash),
    Link(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    change: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            change: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

impl Capture {
    pub(super) fn for_plan(
        plan: &SpawnPlan,
        project: &Path,
        private_temp: &PinnedDir,
    ) -> Option<Self> {
        let SpawnPlan::Launcher { profile, .. } = plan.policy() else {
            return None;
        };
        if !profile.worker_jail || !project_controls::enabled(profile.mode) {
            return None;
        }
        // The child's own scratch is not a checkout. Keep the backup under the
        // daemon's private task directory, unlinked before any child can open it.
        let roots = profile
            .write_allow_roots()
            .into_iter()
            .filter(|root| *root != profile.temp_dir);
        Some(Self::start(roots, project, private_temp))
    }

    fn start<'a>(
        roots: impl IntoIterator<Item = &'a Path>,
        project: &Path,
        private_temp: &PinnedDir,
    ) -> Self {
        let archive = (|| -> io::Result<File> {
            let name = random_temp_name()?;
            let file = private_temp.open_new_file(&name)?;
            private_temp.remove_file(&name)?;
            Ok(file)
        })()
        .ok();
        let mut scans = roots
            .into_iter()
            .map(|path| {
                let before = open_root(path).map(|dir| {
                    let mut scanner = Scanner::new(archive.as_ref());
                    scanner.scan_listed(&dir);
                    (dir, scanner)
                });
                (path, before)
            })
            .collect::<Vec<_>>();
        scan_baseline_link_targets(&mut scans);
        let roots = scans
            .into_iter()
            .map(|(path, scan)| Root {
                path: path.to_owned(),
                before: scan.map(|(dir, scanner)| (dir, scanner.scan)),
            })
            .collect();
        Self {
            roots,
            archive,
            project: project.to_owned(),
        }
    }

    pub(super) fn finish(self, stopped: bool) -> Option<String> {
        let mut result = Changes::default();
        for root in self.roots {
            let Ok((dir, before)) = root.before else {
                result.unrestored.insert(root.path);
                continue;
            };
            if !stopped || before.capped || !current_root(&dir) {
                result.unrestored.insert(root.path);
                continue;
            }
            let after = Scanner::run(&dir, &before.targets);
            if after.capped {
                result.unrestored.insert(root.path);
                continue;
            }
            result.undo(&dir, before, after, self.archive.as_ref());
        }
        result.note(&self.project)
    }
}

#[cfg(test)]
#[path = "control_rollback_tests.rs"]
mod tests;

fn open_root(path: &Path) -> io::Result<PinnedDir> {
    // Neither the root nor any ancestor is allowed to be redirected by a link.
    let slash = PinnedDir::open(Path::new("/"))?;
    open_below(
        &slash,
        path.strip_prefix("/").map_err(io::Error::other)?,
        false,
    )
}

fn current_root(dir: &PinnedDir) -> bool {
    open_root(dir.path()).is_ok_and(|current| dir.same_identity(&current).unwrap_or(false))
}

fn open_below(root: &PinnedDir, relative: &Path, create: bool) -> io::Result<PinnedDir> {
    let mut parent = root.open_dir_at(OsStr::new("."))?;
    for part in relative.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        parent = match parent.open_dir_at(name) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                parent.create_dir_at(name)?
            }
            result => result?,
        };
    }
    Ok(parent)
}

fn entry_meta(parent: &PinnedDir, name: &OsStr) -> io::Result<Metadata> {
    // The fd prefix pins the parent even if another writer replaces its name.
    fs::symlink_metadata(fd_path(parent, name))
}

fn fd_path(parent: &PinnedDir, name: &OsStr) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(name)
}

struct Scanner<'file> {
    entries_left: usize,
    hash_left: u64,
    archive: Option<&'file File>,
    links: Vec<PathBuf>,
    scan: Scan,
}

impl<'file> Scanner<'file> {
    fn new(archive: Option<&'file File>) -> Self {
        Self {
            entries_left: MAX_CONTROL_ENTRIES,
            hash_left: HASH_BUDGET,
            archive,
            links: Vec::new(),
            scan: Scan::default(),
        }
    }

    fn run(root: &PinnedDir, extra: &BTreeSet<PathBuf>) -> Scan {
        let mut scanner = Self::new(None);
        scanner.scan_listed(root);
        for path in extra {
            if scanner.scan.capped {
                break;
            }
            scanner.scan_path(root, path);
        }
        scanner.scan
    }

    fn scan_listed(&mut self, root: &PinnedDir) {
        for path in project_controls::listed_paths(root.path()) {
            self.scan_path(
                root,
                path.strip_prefix(root.path())
                    .expect("listed path under root"),
            );
            if self.scan.capped {
                break;
            }
        }
    }

    fn scan_path(&mut self, root: &PinnedDir, path: &Path) {
        if self.scan.entries.contains_key(path) {
            return;
        }
        let Some((parent, name)) = path.parent().zip(path.file_name()) else {
            return;
        };
        // Charge intermediate components as well as directory entries.
        let Some(left) = self.entries_left.checked_sub(parent.components().count()) else {
            self.scan.capped = true;
            return;
        };
        self.entries_left = left;
        match open_below(root, parent, false) {
            Ok(parent) => self.visit(&parent, name, path, path.components().count() - 1),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            // A linked worktree's .git pointer has no children at this spelling.
            Err(error)
                if error.kind() == io::ErrorKind::NotADirectory
                    && parent == Path::new(project_controls::GIT_ENTRY)
                    && project_controls::is_git_pointer(&root.path().join(parent)) => {}
            Err(_) => {
                self.scan.unverified.insert(path.to_owned());
            }
        }
    }

    fn visit(&mut self, parent: &PinnedDir, name: &OsStr, path: &Path, depth: usize) {
        if self.entries_left == 0 || depth > MAX_CONTROL_DEPTH {
            self.scan.capped = true;
            return;
        }
        self.entries_left -= 1;
        let entry = match self.read_entry(parent, name) {
            Ok(Some(entry)) => entry,
            Ok(None) => return,
            Err(_) => {
                self.scan.unverified.insert(path.to_owned());
                return;
            }
        };
        let walk = entry.state == State::Dir;
        if matches!(entry.state, State::Link(_)) && path != Path::new(project_controls::GIT_ENTRY) {
            self.links.push(path.to_owned());
        }
        self.scan.entries.insert(path.to_owned(), entry);
        if walk && self.visit_dir(parent, name, path, depth).is_err() {
            self.scan.unverified.insert(path.to_owned());
        }
    }

    fn visit_dir(
        &mut self,
        parent: &PinnedDir,
        name: &OsStr,
        path: &Path,
        depth: usize,
    ) -> io::Result<()> {
        let dir = parent.open_dir_at(name)?;
        for entry in dir.unix_entries()? {
            let (name, _) = entry?;
            self.visit(&dir, &name, &path.join(&name), depth + 1);
            if self.scan.capped {
                break;
            }
        }
        Ok(())
    }

    fn read_entry(&mut self, parent: &PinnedDir, name: &OsStr) -> io::Result<Option<Entry>> {
        let meta = match entry_meta(parent, name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let stamp = Stamp::from(&meta);
        let mut copy = None;
        let state = if meta.is_symlink() {
            State::Link(fs::read_link(fd_path(parent, name))?)
        } else if meta.is_dir() {
            State::Dir
        } else if meta.is_file() {
            let want_copy = self.archive.is_some() && meta.len() <= COPY_LIMIT as u64;
            let (hash, bytes) = hash_file(parent, name, stamp, &mut self.hash_left, want_copy)?;
            if let (Some(archive), Some(bytes)) = (self.archive.as_mut(), bytes) {
                use std::io::Seek;
                let offset = archive.stream_position()?;
                if archive.write_all(&bytes).is_ok() {
                    copy = Some((offset, bytes.len()));
                }
            }
            State::File(hash)
        } else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        Ok(Some(Entry { state, stamp, copy }))
    }
}

fn scan_baseline_link_targets(scans: &mut [(&Path, io::Result<(PinnedDir, Scanner<'_>)>)]) {
    // Targets may live in a different writable checkout. Only links present
    // in the baseline can add targets; the post-command scan cannot widen it.
    while let Some((origin, link)) =
        scans
            .iter_mut()
            .enumerate()
            .find_map(|(index, (_, result))| {
                let (_, scanner) = result.as_mut().ok()?;
                if scanner.scan.capped {
                    return None;
                }
                scanner.links.pop().map(|link| (index, link))
            })
    {
        let absolute = scans[origin].0.join(&link);
        let target = aft_base::policy_path::try_policy_path(&absolute).ok();
        let destination = target.as_ref().and_then(|target| {
            if absolute.starts_with(target) {
                return None;
            }
            scans
                .iter()
                .enumerate()
                .filter_map(|(index, (root, result))| {
                    let relative = target.strip_prefix(root).ok()?;
                    if relative.file_name().is_none() || result.is_err() {
                        return None;
                    }
                    Some((index, root.components().count(), relative))
                })
                .max_by_key(|(_, depth, _)| *depth)
        });
        if let Some((index, _, relative)) = destination {
            let (dir, scanner) = scans[index].1.as_mut().expect("resolved writable root");
            if !scanner.scan.capped && scanner.scan.targets.insert(relative.to_owned()) {
                scanner.scan_path(dir, relative);
            }
        } else if let Ok((_, scanner)) = &mut scans[origin].1 {
            scanner.scan.unverified.insert(link);
        }
    }
}

fn hash_file(
    parent: &PinnedDir,
    name: &OsStr,
    stamp: Stamp,
    budget: &mut u64,
    copy: bool,
) -> io::Result<(blake3::Hash, Option<Vec<u8>>)> {
    let mut file = parent.open_file(name, false)?;
    let metadata = file.metadata()?;
    if Stamp::from(&metadata) != stamp || metadata.len() > *budget {
        return Err(io::Error::other(
            "control file changed or exceeded the hash budget",
        ));
    }
    let mut hash = blake3::Hasher::new();
    let mut bytes = copy.then(Vec::new);
    let mut buffer = [0; 8192];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        *budget = budget
            .checked_sub(len as u64)
            .ok_or_else(|| io::Error::other("control file exceeded the hash budget"))?;
        hash.update(&buffer[..len]);
        if let Some(copy) = &mut bytes {
            if copy.len() + len > COPY_LIMIT {
                return Err(io::Error::other(
                    "control file grew while collecting the baseline",
                ));
            }
            copy.extend_from_slice(&buffer[..len]);
        }
    }
    if Stamp::from(&file.metadata()?) != stamp {
        return Err(io::Error::other("control file changed while being read"));
    }
    Ok((hash.finalize(), bytes))
}

#[derive(Default)]
struct Changes {
    undone: BTreeSet<PathBuf>,
    unrestored: BTreeSet<PathBuf>,
}

impl Changes {
    fn undo(&mut self, root: &PinnedDir, before: Scan, after: Scan, archive: Option<&File>) {
        let unverified = before
            .unverified
            .union(&after.unverified)
            .collect::<BTreeSet<_>>();
        self.unrestored
            .extend(unverified.iter().map(|path| root.path().join(path)));
        let unknown = |path: &Path| {
            unverified
                .iter()
                .any(|entry| path.starts_with(entry) || entry.starts_with(path))
        };
        let mut budget = HASH_BUDGET;
        // An empty directory can only be removed after its added children.
        for (path, entry) in after.entries.iter().rev() {
            if !before.entries.contains_key(path) && !unknown(path) {
                let result = undo_entry(root, path, None, Some(entry), archive, &mut budget);
                self.record(root, path, result);
            }
        }
        // Restore deleted directories before the files they contained.
        for (path, entry) in &before.entries {
            let current = after.entries.get(path);
            if !unknown(path)
                && !current.is_some_and(|other| {
                    other.state == entry.state && other.stamp.mode == entry.stamp.mode
                })
            {
                let result = undo_entry(root, path, Some(entry), current, archive, &mut budget);
                self.record(root, path, result);
            }
        }
    }

    fn record(&mut self, root: &PinnedDir, path: &Path, result: io::Result<()>) {
        let path = root.path().join(path);
        if result.is_ok() {
            self.undone.insert(path);
        } else {
            self.unrestored.insert(path);
        }
    }

    fn note(&self, project: &Path) -> Option<String> {
        let paths = |set: &BTreeSet<PathBuf>| {
            set.iter()
                .map(|path| {
                    let path = aft_base::path_identity::normalize_path(path);
                    let path = path
                        .strip_prefix(project)
                        .ok()
                        .filter(|relative| !relative.as_os_str().is_empty())
                        .unwrap_or(&path);
                    path.to_string_lossy().escape_debug().to_string()
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut lines = Vec::new();
        if !self.undone.is_empty() {
            lines.push(format!("AFT undid changes to project control files, which worker commands can't change: {}.", paths(&self.undone)));
        }
        if !self.unrestored.is_empty() {
            lines.push(format!("AFT could not restore these project control paths; ask the agent that started you to check them: {}.", paths(&self.unrestored)));
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

fn undo_entry(
    root: &PinnedDir,
    path: &Path,
    before: Option<&Entry>,
    after: Option<&Entry>,
    archive: Option<&File>,
    budget: &mut u64,
) -> io::Result<()> {
    if !current_root(root) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let (relative_parent, name) = path
        .parent()
        .zip(path.file_name())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let parent = open_below(root, relative_parent, before.is_some() && after.is_none())?;
    let check = |budget: &mut u64| {
        // A pinned parent alone is not enough: another writer could move it
        // out of the checkout while AFT prepares the replacement.
        if !current_root(root)
            || !parent.same_identity(&open_below(root, relative_parent, false)?)?
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        check_after(&parent, name, after, budget)
    };
    let restored_bytes = match before {
        Some(Entry {
            state: State::File(hash),
            copy,
            ..
        }) => {
            let (offset, len) = copy.ok_or(io::ErrorKind::InvalidData)?;
            let mut bytes = vec![0; len];
            archive
                .ok_or(io::ErrorKind::InvalidData)?
                .read_exact_at(&mut bytes, offset)?;
            if blake3::hash(&bytes) != *hash {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Some(bytes)
        }
        _ => None,
    };
    let before_dir = before.is_some_and(|entry| entry.state == State::Dir);
    let after_dir = after.is_some_and(|entry| entry.state == State::Dir);
    if let Some(entry) = before.filter(|_| !before_dir) {
        let temporary = random_temp_name()?;
        match (&entry.state, restored_bytes) {
            (State::File(_), Some(bytes)) => {
                let mut file = parent.open_new_file(&temporary)?;
                if let Err(error) = file.write_all(&bytes).and_then(|()| {
                    file.set_permissions(Permissions::from_mode(entry.stamp.mode & 0o777))
                }) {
                    let _ = parent.remove_file(&temporary);
                    return Err(error);
                }
            }
            (State::Link(target), _) => {
                std::os::unix::fs::symlink(target, fd_path(&parent, &temporary))?
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        let result = (|| {
            check(budget)?;
            if after_dir {
                remove_dir(&parent, name)?;
            }
            if after.is_none() || after_dir {
                rename_new(&parent, &temporary, name)
            } else {
                parent.rename(&temporary, name)
            }
        })();
        if result.is_err() {
            let _ = parent.remove_file(&temporary);
        }
        return result;
    }
    check(budget)?;
    if before_dir && after_dir {
        let dir = parent.open_dir_at(name)?;
        return set_mode(&dir, before.unwrap().stamp.mode);
    }
    if after_dir {
        remove_dir(&parent, name)?;
    } else if after.is_some() {
        parent.remove_file(name)?;
    }
    if let Some(before) = before {
        let dir = parent.create_dir_at(name)?;
        set_mode(&dir, before.stamp.mode)?;
    }
    Ok(())
}

fn check_after(
    parent: &PinnedDir,
    name: &OsStr,
    expected: Option<&Entry>,
    budget: &mut u64,
) -> io::Result<()> {
    let unchanged = match (entry_meta(parent, name), expected) {
        (Err(error), None) => error.kind() == io::ErrorKind::NotFound,
        (Ok(metadata), Some(entry)) => {
            let stamp = Stamp::from(&metadata);
            match &entry.state {
                // Removing our own children alters the directory's ctime. Its
                // identity must still match and rmdir must see it empty.
                State::Dir => {
                    (stamp.dev, stamp.ino, stamp.mode)
                        == (entry.stamp.dev, entry.stamp.ino, entry.stamp.mode)
                }
                State::File(hash) => {
                    stamp == entry.stamp
                        && hash_file(parent, name, stamp, budget, false)?.0 == *hash
                }
                State::Link(target) => {
                    stamp == entry.stamp && fs::read_link(fd_path(parent, name))? == *target
                }
            }
        }
        _ => false,
    };
    if unchanged {
        Ok(())
    } else {
        Err(io::ErrorKind::Interrupted.into())
    }
}

fn remove_dir(parent: &PinnedDir, name: &OsStr) -> io::Result<()> {
    let name = os_cstring(name)?;
    result_from_syscall(unsafe {
        libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR)
    })
}

fn set_mode(dir: &PinnedDir, mode: u32) -> io::Result<()> {
    result_from_syscall(unsafe { libc::fchmod(dir.as_raw_fd(), mode & 0o777) })
}

fn rename_new(dir: &PinnedDir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let from = os_cstring(from)?;
    let to = os_cstring(to)?;
    result_from_syscall(unsafe {
        libc::renameat2(
            dir.as_raw_fd(),
            from.as_ptr(),
            dir.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    })
}

fn result_from_syscall(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

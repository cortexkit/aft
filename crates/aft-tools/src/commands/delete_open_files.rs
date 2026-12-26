//! The check that lets `delete_file` remove a SQLite file under the temporary
//! directory: no process uses the requested files.
//!
//! On Linux, `authorize_delete_location` admits such a file, and
//! the open-file check must pass before the first unlink. On the other
//! platforms the access policy refuses the file, thus there is no check here.

use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Instant;

use super::delete_tree::TreeManifest;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

#[cfg(target_os = "linux")]
type Identity = (u64, u64);

#[cfg(target_os = "linux")]
struct Target {
    requested: String,
    location: PathBuf,
    entries: Option<Vec<super::delete_tree::TreeEntry>>,
}

#[cfg(target_os = "linux")]
enum ScanResult {
    Free(std::collections::HashSet<Identity>),
    Changed,
    InUse(String, String),
}

/// The scan has its own threads. A stat of a file on a dead mount can hang, and
/// must not take the threads that all file tools share. When all threads here
/// hang, the checks fail and the deletes are refused.
#[cfg(target_os = "linux")]
static SCAN_POOL: std::sync::LazyLock<crate::bounded_io::IsolatedPool> =
    std::sync::LazyLock::new(|| crate::bounded_io::IsolatedPool::new(2));

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(crate) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Make the scans of this thread fail as a scan that is too slow.
    pub(crate) static FAIL_SCANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Simulate a slow directory walk inside the open-file scan only.
    pub(crate) static FAIL_TREE_WALKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The targets of one call that no scan examined yet.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct OpenFileCheck {
    pending: Vec<Target>,
}

#[cfg(target_os = "linux")]
impl OpenFileCheck {
    /// Add a target of a batch, so that the first scan examines it too.
    pub(crate) fn add(&mut self, requested: &str, location: &Path) {
        if !self
            .pending
            .iter()
            .any(|target| target.location == location)
        {
            self.pending.push(Target {
                requested: requested.to_owned(),
                location: location.to_owned(),
                entries: None,
            });
        }
    }

    pub(crate) fn check_entry(
        &mut self,
        req: &RawRequest,
        ctx: &AppContext,
        requested: &Path,
        location: &Path,
        identity: impl FnOnce() -> Option<Identity>,
    ) -> Result<(), Response> {
        self.check(req, ctx, requested, location, None, identity)
    }

    pub(crate) fn check_tree(
        &mut self,
        req: &RawRequest,
        ctx: &AppContext,
        requested: &Path,
        location: &Path,
        manifest: &TreeManifest,
    ) -> Result<(), Response> {
        self.check(req, ctx, requested, location, Some(manifest), || None)
    }

    /// Refuse when a process uses a target that contains a SQLite file under
    /// the temporary directory. Call this directly before each unlink or tree
    /// removal. `location` is the last authorized location of its entry.
    ///
    /// The first call examines all targets, so a held member of a batch stops
    /// the batch before a deletion. Each later call examines its own target
    /// again, because programs can open or move files in the meantime.
    ///
    /// A scan uses paths, so another program can put a different file there.
    /// The unlink checks its entry's identity against the scan; a tree uses
    /// the manifest's identities both here and during removal.
    ///
    /// This race stays: a process can open a file between the scan and its
    /// unlink, because Linux cannot unlink a file on the condition that no
    /// process has it open.
    fn check(
        &mut self,
        req: &RawRequest,
        ctx: &AppContext,
        requested: &Path,
        location: &Path,
        manifest: Option<&TreeManifest>,
        identity: impl FnOnce() -> Option<Identity>,
    ) -> Result<(), Response> {
        self.add(&requested.to_string_lossy(), location);
        let guarded = ctx.access_policy(&req.id)?.standalone_temp_guard_roots;
        let is_guarded = |location: &Path| guarded.iter().any(|root| location.starts_with(root));
        let current_guarded = is_guarded(location);
        let targets = std::mem::take(&mut self.pending)
            .into_iter()
            .filter(|target| is_guarded(&target.location))
            .map(|mut target| {
                if target.location == location {
                    target.entries = manifest.map(|manifest| manifest.entries.clone());
                }
                target
            })
            .collect();
        match scan(req, targets)? {
            ScanResult::Free(examined)
                if !current_guarded
                    || manifest.is_some()
                    || identity().is_some_and(|id| examined.contains(&id)) =>
            {
                return Ok(())
            }
            _ => {}
        }
        Err(Response::error(
            &req.id,
            "path_changed",
            format!(
                "delete_file: '{}' changed during the delete, so it was not deleted",
                requested.display()
            ),
        ))
    }
}

/// The objects at `targets`, by device and inode, when no process uses them.
#[cfg(target_os = "linux")]
fn scan(req: &RawRequest, targets: Vec<Target>) -> Result<ScanResult, Response> {
    let Some(first) = targets.first() else {
        return Ok(ScanResult::Free(Default::default()));
    };
    #[cfg(test)]
    SCANS.with(|scans| scans.set(scans.get() + 1));
    let first = first.location.clone();
    // The scan thread does not know the tool names of this request.
    let delete_tool = aft_base::host_tool_names::reply_tool_name("aft_delete");
    // A scan that fails or is too slow does not show that the files are free.
    #[cfg(test)]
    let fail = FAIL_SCANS.with(std::cell::Cell::get);
    #[cfg(test)]
    let fail_walk = FAIL_TREE_WALKS.with(std::cell::Cell::get);
    let scanned = SCAN_POOL.run(&first, None, move |_| {
        #[cfg(test)]
        if fail {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        #[cfg(test)]
        FAIL_TREE_WALKS.set(fail_walk);
        // Stop before the caller stops waiting for this thread.
        linux::refusal(
            &targets,
            delete_tool,
            Instant::now() + crate::bounded_io::IO_BUDGET * 9 / 10,
        )
    })
    .map_err(|error| {
        // `null`: the scan is for all targets and refused no specific one.
        Response::error_with_data(
            &req.id,
            "unsafe_temp_path",
            format!("AFT could not check whether a process uses the requested files, so it did not delete them: {error}"),
            serde_json::json!({ "refused_file": null }),
        )
    })?;
    match scanned {
        ScanResult::InUse(requested, message) => Err(Response::error_with_data(
            &req.id,
            "unsafe_temp_path",
            message,
            serde_json::json!({ "refused_file": requested }),
        )),
        other => Ok(other),
    }
}

/// The access policy already refused each SQLite file on this platform.
#[cfg(not(target_os = "linux"))]
#[derive(Default)]
pub(crate) struct OpenFileCheck;

#[cfg(not(target_os = "linux"))]
impl OpenFileCheck {
    pub(crate) fn add(&mut self, _requested: &str, _location: &Path) {}

    pub(crate) fn check_entry(
        &mut self,
        _req: &RawRequest,
        _ctx: &AppContext,
        _requested: &Path,
        _location: &Path,
        _identity: impl FnOnce() -> Option<(u64, u64)>,
    ) -> Result<(), Response> {
        Ok(())
    }

    pub(crate) fn check_tree(
        &mut self,
        _req: &RawRequest,
        _ctx: &AppContext,
        _requested: &Path,
        _location: &Path,
        _manifest: &TreeManifest,
    ) -> Result<(), Response> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsStr;
    use std::io;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use super::{Identity, ScanResult, Target};
    use crate::access_policy::temp::{
        has_sqlite_file_name, is_sqlite_file, TempDenial, TempReason,
    };
    use crate::access_policy::AccessOperation;
    use crate::commands::delete_tree::{NodeKind, TreeEntry};

    const COMPANIONS: [&str; 3] = ["-wal", "-shm", "-journal"];

    /// The entries of the targets by device and inode. A path is not
    /// sufficient: a holder can use a bind mount or an old name.
    #[derive(Default)]
    struct Entries {
        /// The path and the index of its target.
        by_identity: HashMap<(u64, u64), (PathBuf, usize)>,
        inodes: HashSet<u64>,
        /// The locations of the targets, canonical and without a final link.
        locations: Vec<PathBuf>,
        /// `fdinfo` and `maps` can give other inode numbers than stat, so the
        /// numbers cannot exclude a file. This is so on overlayfs.
        stat_all: bool,
    }

    impl Entries {
        /// Whether a file with this number in `fdinfo` or `maps` can be an entry.
        fn can_contain(&self, inode: u64) -> bool {
            self.stat_all || self.inodes.contains(&inode)
        }

        fn add(&mut self, path: PathBuf, metadata: &std::fs::Metadata, target: usize) {
            self.record(path, (metadata.dev(), metadata.ino()), target);
        }

        fn record(&mut self, path: PathBuf, identity: Identity, target: usize) {
            self.inodes.insert(identity.1);
            self.by_identity.entry(identity).or_insert((path, target));
        }
    }

    #[cfg(test)]
    thread_local! {
        /// The files of processes that `lookup` examined on this thread.
        static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    enum Use {
        Open,
        WorkingFolder,
        Locked,
    }

    pub(super) fn refusal(
        targets: &[Target],
        delete_tool: &str,
        deadline: Instant,
    ) -> io::Result<ScanResult> {
        let mut entries = Entries {
            locations: targets
                .iter()
                .map(|target| target.location.clone())
                .collect(),
            stat_all: targets.iter().any(|target| {
                on_overlayfs(&target.location) || target.location.parent().is_some_and(on_overlayfs)
            }),
            ..Default::default()
        };
        let mut sqlite = false;
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        for (index, target) in targets.iter().enumerate() {
            let mut pending = Vec::new();
            let mut inspected = HashSet::new();
            if let Some(recorded) = &target.entries {
                let mut check = RecordedTarget {
                    entries: &mut entries,
                    sqlite: &mut sqlite,
                    pending: &mut pending,
                    inspected: &mut inspected,
                    index,
                    deadline,
                    user,
                };
                if let Some(result) = check.collect(target, recorded)? {
                    return Ok(result);
                }
            } else {
                pending.push(target.location.clone());
                if !target.location.is_dir() && is_sqlite_file(&target.location) {
                    pending.extend(companions(&target.location));
                }
            }
            while let Some(path) = pending.pop() {
                in_time(deadline)?;
                if !inspected.insert(path.clone()) {
                    continue;
                }
                let Some(metadata) = metadata(&path)? else {
                    continue;
                };
                // Later batch members don't yet have a delete manifest. Walk
                // them here so a held file there can still stop the first unlink.
                if metadata.is_dir() && target.entries.is_none() {
                    #[cfg(test)]
                    if super::FAIL_TREE_WALKS.get() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    for entry in std::fs::read_dir(&path)? {
                        pending.push(entry?.path());
                    }
                }
                add_linked_companion(&mut pending, &path, &metadata);
                if is_sqlite_file(&path) {
                    if metadata.uid() != user {
                        return Ok(refuse_other_owner(target, path));
                    }
                    sqlite = true;
                }
                entries.add(path, &metadata, index);
            }
        }
        let examined = entries.by_identity.keys().copied().collect();
        if !sqlite {
            return Ok(ScanResult::Free(examined));
        }
        let Some((pid, entry, target, usage)) = find_user(&entries, deadline)? else {
            return Ok(ScanResult::Free(examined));
        };
        let Target {
            requested,
            location,
            ..
        } = &targets[target];
        let entry = match entry.strip_prefix(location) {
            Ok(relative) if relative.as_os_str().is_empty() => PathBuf::from(requested),
            Ok(relative) => Path::new(requested).join(relative),
            Err(_) => entry.clone(),
        };
        let name = std::fs::read(format!("/proc/{pid}/comm")).unwrap_or_default();
        let name = String::from_utf8_lossy(name.trim_ascii());
        // Linux can hide the name of another program (`hidepid`).
        let process = if name.is_empty() {
            format!("process {pid}")
        } else {
            format!("process {pid} ({name})")
        };
        let usage = match usage {
            Use::Open => format!("has '{}' open", entry.display()),
            Use::WorkingFolder => format!("has its working folder in '{}'", entry.display()),
            Use::Locked => format!("has a lock on '{}'", entry.display()),
        };
        Ok(ScanResult::InUse(
            requested.clone(),
            format!("temporary path '{requested}' contains a SQLite file, and {process} {usage}; AFT did not delete it. Stop this program, then call {delete_tool} again"),
        ))
    }

    struct RecordedTarget<'a> {
        entries: &'a mut Entries,
        sqlite: &'a mut bool,
        pending: &'a mut Vec<PathBuf>,
        inspected: &'a mut HashSet<PathBuf>,
        index: usize,
        deadline: Instant,
        user: u32,
    }

    impl RecordedTarget<'_> {
        fn collect(
            &mut self,
            target: &Target,
            recorded: &[TreeEntry],
        ) -> io::Result<Option<ScanResult>> {
            let Some(root) = recorded.first() else {
                return Ok(Some(ScanResult::Changed));
            };
            let registered = aft_base::live_db_files::RegisteredFiles::snapshot();
            for entry in recorded {
                in_time(self.deadline)?;
                let (Ok(relative), Some(identity)) =
                    (entry.path.strip_prefix(&root.path), entry.identity)
                else {
                    return Ok(Some(ScanResult::Changed));
                };
                let path = if relative.as_os_str().is_empty() {
                    target.location.clone()
                } else {
                    target.location.join(relative)
                };
                let directory = entry.kind == NodeKind::Directory;
                if entry.possible_db_alias
                    || has_sqlite_file_name(&path, directory)
                    || registered.contains(&path, identity)
                {
                    let Some(metadata) = metadata(&path)? else {
                        return Ok(Some(ScanResult::Changed));
                    };
                    if (metadata.dev(), metadata.ino()) != identity {
                        return Ok(Some(ScanResult::Changed));
                    }
                    self.inspected.insert(path.clone());
                    add_linked_companion(self.pending, &path, &metadata);
                    if is_sqlite_file(&path) {
                        if metadata.uid() != self.user {
                            return Ok(Some(refuse_other_owner(target, path)));
                        }
                        *self.sqlite = true;
                        if !directory {
                            // A database can acquire companions after the delete made its list.
                            self.pending.extend(companions(&path));
                        }
                    }
                }
                self.entries.record(path, identity, self.index);
            }
            Ok(None)
        }
    }

    fn metadata(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn add_linked_companion(pending: &mut Vec<PathBuf>, path: &Path, metadata: &std::fs::Metadata) {
        // SQLite follows a link at the name of a companion file, so a process
        // can have the target open.
        if metadata.is_symlink() && is_companion(path) {
            pending.extend(path.canonicalize().ok().filter(|target| target.is_file()));
        }
    }

    fn refuse_other_owner(target: &Target, entry: PathBuf) -> ScanResult {
        // The scan cannot see the files of a different user's processes.
        let denial = TempDenial {
            entry,
            reason: TempReason::SqliteFile,
        };
        let message = denial.message(
            Path::new(&target.requested),
            &target.location,
            AccessOperation::Write,
        );
        ScanResult::InUse(target.requested.clone(), message)
    }

    /// Also `true` when the file system is not known, because stat of all files
    /// is slower but always correct.
    fn on_overlayfs(path: &Path) -> bool {
        const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return true;
        };
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: a NUL-terminated path and a writable result.
        if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return true;
        }
        // SAFETY: a successful statfs initialized the structure.
        unsafe { stat.assume_init() }.f_type as i64 == OVERLAYFS_SUPER_MAGIC
    }

    fn in_time(deadline: Instant) -> io::Result<()> {
        if Instant::now() < deadline {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the scan of the processes took too long",
        ))
    }

    fn is_companion(path: &Path) -> bool {
        let name = path.as_os_str().as_bytes();
        COMPANIONS
            .iter()
            .any(|suffix| name.ends_with(suffix.as_bytes()))
    }

    /// The other files that SQLite uses together with `path`, which can be the
    /// database or one of its companions.
    fn companions(path: &Path) -> Vec<PathBuf> {
        let name = path.as_os_str().as_bytes();
        let base = COMPANIONS
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix.as_bytes()))
            .unwrap_or(name);
        std::iter::once("")
            .chain(COMPANIONS)
            .map(|suffix| [base, suffix.as_bytes()].concat())
            .filter(|file| file != name)
            .map(|file| PathBuf::from(std::ffi::OsString::from_vec(file)))
            .collect()
    }

    type Found = (PathBuf, usize, Use);

    /// Find a process that has a file of `entries` open or mapped, or has its
    /// working folder there.
    ///
    /// The kernel does not show the descriptors of the processes of other
    /// users, and of some processes of this user (for example ssh-agent and
    /// browser sandboxes). Such processes are always present, thus a refusal
    /// because of them would refuse each call. For them, the list of all locks
    /// is examined: each SQLite connection to a database in WAL mode keeps a
    /// lock on its `-shm` file, and in the other modes a transaction keeps one
    /// on the database.
    ///
    /// Limits, which make a use invisible:
    /// - A process whose descriptors are not shown and that has no lock.
    /// - A process in a different process namespace.
    /// - A thread with its own descriptor table, while the main thread lives.
    /// - A working folder that the process reached through a bind mount.
    fn find_user(
        entries: &Entries,
        deadline: Instant,
    ) -> io::Result<Option<(u32, PathBuf, usize, Use)>> {
        let mut own_process_seen = false;
        let mut examined = HashSet::new();
        for process in std::fs::read_dir("/proc")? {
            in_time(deadline)?;
            let process = process?;
            let Some(pid) = process
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let root = process.path();
            let mut tasks = vec![root.clone()];
            match std::fs::read_dir(root.join("fd")) {
                // A process of a different user. Some kernels refuse the list of
                // an own process too, after its main thread ended.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied && !is_own(&root) => {
                    continue
                }
                descriptors => {
                    let first = readable(descriptors)?.and_then(|mut list| list.next());
                    // After the main thread ended, the kernel shows nothing for
                    // the process, but its other threads can have files open.
                    if first.is_none() {
                        for task in readable(std::fs::read_dir(root.join("task")))?
                            .into_iter()
                            .flatten()
                        {
                            tasks.extend(readable(task)?.map(|task| task.path()));
                        }
                    }
                    // The folder of a protected process also belongs to this
                    // user, so only a list that opens shows the descriptors.
                    if first.is_some()
                        || tasks
                            .iter()
                            .skip(1)
                            .any(|task| std::fs::read_dir(task.join("fd")).is_ok())
                    {
                        examined.insert(pid);
                    }
                }
            }
            own_process_seen |= pid == std::process::id();
            for task in tasks {
                if let Some((path, target, usage)) = task_use(entries, &task, deadline)? {
                    return Ok(Some((pid, path, target, usage)));
                }
            }
        }
        if !own_process_seen {
            // Without this process in it, /proc does not describe this system.
            return Err(io::Error::other("/proc does not show this process"));
        }
        let locks = std::fs::read_to_string("/proc/locks")?;
        Ok(lock_holder(entries, &examined, &locks))
    }

    /// A process outside `examined` that has a lock on a file of `entries`.
    /// `locks` has lines such as
    /// `1: POSIX  ADVISORY  READ 2667 00:23:121538409 128 128`.
    ///
    /// The device number is different from stat on btrfs, so only the inode
    /// number counts. A file with the same number on a different file system
    /// can cause a refusal, never a deletion.
    fn lock_holder(
        entries: &Entries,
        examined: &HashSet<u32>,
        locks: &str,
    ) -> Option<(u32, PathBuf, usize, Use)> {
        locks.lines().find_map(|line| {
            let file = line
                .split_whitespace()
                .position(|word| word.split(':').count() == 3 && !word.ends_with(':'))?;
            let mut words = line.split_whitespace().skip(file.checked_sub(1)?);
            let pid = words.next()?.parse::<u32>().ok()?;
            let inode = words.next()?.rsplit(':').next()?.parse::<u64>().ok()?;
            if examined.contains(&pid) || !entries.inodes.contains(&inode) {
                return None;
            }
            let ((_, _), (path, target)) = entries
                .by_identity
                .iter()
                .find(|((_, known), _)| *known == inode)?;
            Some((pid, path.clone(), *target, Use::Locked))
        })
    }

    /// Whether the process with this folder in /proc runs as this user.
    fn is_own(root: &Path) -> bool {
        // SAFETY: geteuid has no preconditions and always succeeds.
        std::fs::metadata(root).is_ok_and(|metadata| metadata.uid() == unsafe { libc::geteuid() })
    }

    /// The first use that `root`, the folder of a process or thread in /proc,
    /// shows.
    fn task_use(entries: &Entries, root: &Path, deadline: Instant) -> io::Result<Option<Found>> {
        let found = |(path, target): &(PathBuf, usize), usage| (path.clone(), *target, usage);
        if let Some(entry) = open_file(entries, root, deadline)? {
            return Ok(Some(found(entry, Use::Open)));
        }
        if let Some(folder) = readable(std::fs::read_link(root.join("cwd")))? {
            if let Some(entry) = working_folder(entries, &folder, &root.join("cwd"))? {
                return Ok(Some(found(entry, Use::WorkingFolder)));
            }
        }
        if let Some(maps) = readable(std::fs::read(root.join("maps")))? {
            if let Some(entry) = mapped_file(entries, root, &maps, deadline)? {
                return Ok(Some(found(entry, Use::Open)));
            }
        }
        Ok(None)
    }

    /// One process can have very many descriptors and mappings, so the loops
    /// over them also examine the deadline.
    const DEADLINE_STEPS: usize = 256;

    fn open_file<'a>(
        entries: &'a Entries,
        root: &Path,
        deadline: Instant,
    ) -> io::Result<Option<&'a (PathBuf, usize)>> {
        let descriptors = readable(std::fs::read_dir(root.join("fd")))?;
        for (step, descriptor) in descriptors.into_iter().flatten().enumerate() {
            if step % DEADLINE_STEPS == 0 {
                in_time(deadline)?;
            }
            let Some(descriptor) = readable(descriptor)? else {
                break;
            };
            if let Some(entry) = descriptor_use(entries, root, &descriptor.file_name())? {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// The entry that is the working folder `link` with the path `folder`. The
    /// path is only a filter that prevents a stat of unrelated folders. In a
    /// different mount namespace, for example with a private /tmp, a different
    /// folder can have the same path.
    fn working_folder<'a>(
        entries: &'a Entries,
        folder: &Path,
        link: &Path,
    ) -> io::Result<Option<&'a (PathBuf, usize)>> {
        if !entries
            .locations
            .iter()
            .any(|location| folder.starts_with(location))
        {
            return Ok(None);
        }
        Ok(readable(std::fs::metadata(link))?
            .and_then(|metadata| entries.by_identity.get(&(metadata.dev(), metadata.ino()))))
    }

    fn mapped_file<'a>(
        entries: &'a Entries,
        root: &Path,
        maps: &[u8],
        deadline: Instant,
    ) -> io::Result<Option<&'a (PathBuf, usize)>> {
        // One file has many lines. Examine it one time.
        let mut last = None;
        for (step, line) in maps.split(|byte| *byte == b'\n').enumerate() {
            if step % DEADLINE_STEPS == 0 {
                in_time(deadline)?;
            }
            let Some((device, inode, path)) = file_of_mapping(line) else {
                continue;
            };
            if !entries.can_contain(inode) || last.replace((device, inode)) == Some((device, inode))
            {
                continue;
            }
            if let Some(entry) = mapped(entries, root, (device, inode), path) {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// Examine one descriptor. Its `fdinfo` gives the inode number without
    /// access to the file. Usually only a descriptor with a known number is
    /// examined with stat, which is faster and does not hang on a dead mount.
    fn descriptor_use<'a>(
        entries: &'a Entries,
        root: &Path,
        number: &OsStr,
    ) -> io::Result<Option<&'a (PathBuf, usize)>> {
        // The kernel refuses `fdinfo` and the file itself with the same check.
        let Some(info) = readable(std::fs::read(root.join("fdinfo").join(number)))? else {
            return Ok(None);
        };
        // Kernels before 5.14 do not give the number.
        if inode_of(&info).is_some_and(|inode| !entries.can_contain(inode)) {
            return Ok(None);
        }
        Ok(lookup(entries, &root.join("fd").join(number)))
    }

    fn inode_of(info: &[u8]) -> Option<u64> {
        let line = info
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(b"ino:"))?;
        std::str::from_utf8(line).ok()?.trim().parse().ok()
    }

    /// `None` for a process that ended or that this user cannot examine. Other
    /// errors, for example no free descriptors, stop the scan.
    fn readable<T>(result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The entry that is the file at `link`. A folder is not a use: a
    /// descriptor of a folder does not use a file in it.
    fn lookup<'a>(entries: &'a Entries, link: &Path) -> Option<&'a (PathBuf, usize)> {
        #[cfg(test)]
        LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
        let metadata = std::fs::metadata(link).ok()?;
        if metadata.is_dir() {
            return None;
        }
        entries.by_identity.get(&(metadata.dev(), metadata.ino()))
    }

    /// Read one line of `maps`: range, mode, offset, device, inode, path.
    /// `None` for memory without a file.
    /// The `map_files` links have the same data, but only root can follow them.
    fn file_of_mapping(line: &[u8]) -> Option<(u64, u64, &[u8])> {
        let mut fields = line.splitn(6, |byte| *byte == b' ');
        let device = std::str::from_utf8(fields.nth(3)?).ok()?;
        let inode = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        let (major, minor) = device.split_once(':')?;
        let device = libc::makedev(
            u32::from_str_radix(major, 16).ok()?,
            u32::from_str_radix(minor, 16).ok()?,
        );
        (inode != 0).then(|| (device, inode, fields.next().unwrap_or_default()))
    }

    fn mapped<'a>(
        entries: &'a Entries,
        root: &Path,
        identity: (u64, u64),
        path: &[u8],
    ) -> Option<&'a (PathBuf, usize)> {
        if let Some(entry) = entries.by_identity.get(&identity) {
            return Some(entry);
        }
        // On btrfs and overlayfs, `maps` and stat give different numbers for
        // one file.
        let path = path.trim_ascii_start().strip_prefix(b"/")?;
        lookup(entries, &root.join("root").join(OsStr::from_bytes(path)))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn soon() -> Instant {
            Instant::now() + std::time::Duration::from_secs(60)
        }

        /// A stat of an unrelated descriptor can hang on a dead mount.
        #[test]
        fn a_scan_examines_no_unrelated_file() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("x.db");
            std::fs::write(&file, "x").unwrap();
            let open = std::fs::File::open(&file).unwrap();
            let info = std::fs::read("/proc/self/fdinfo/0").unwrap();
            if inode_of(&info).is_none() {
                eprintln!("skipped: this kernel gives no inode number in fdinfo");
                return;
            }
            // No file has this number, so each lookup is for an unrelated file.
            let mut entries = Entries::default();
            entries.inodes.insert(u64::MAX);
            LOOKUPS.with(|lookups| lookups.set(0));
            assert!(find_user(&entries, soon()).unwrap().is_none());
            assert_eq!(LOOKUPS.with(std::cell::Cell::get), 0);

            entries.add(file.clone(), &open.metadata().unwrap(), 0);
            let (pid, path, _, _) = find_user(&entries, soon()).unwrap().unwrap();
            assert_eq!((pid, path), (std::process::id(), file));
            assert!(LOOKUPS.with(std::cell::Cell::get) > 0);
        }

        /// In a different mount namespace, the same path can be a different
        /// folder.
        #[test]
        fn a_working_folder_needs_the_path_and_the_identity() {
            let temp = tempfile::tempdir().unwrap();
            let (folder, other) = (temp.path().join("run"), temp.path().join("other"));
            std::fs::create_dir(&folder).unwrap();
            std::fs::create_dir(&other).unwrap();
            let mut entries = Entries {
                locations: vec![folder.clone()],
                ..Default::default()
            };
            entries.add(folder.clone(), &std::fs::metadata(&folder).unwrap(), 0);
            let found =
                |path: &Path, link: &Path| working_folder(&entries, path, link).unwrap().is_some();
            assert!(found(&folder, &folder));
            assert!(!found(&folder, &other));
            assert!(!found(&other, &folder));
        }

        /// On overlayfs, the numbers of the kernel cannot exclude a file.
        #[test]
        fn files_with_a_different_inode_number_are_found_with_stat() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("x.db");
            std::fs::write(&file, "x").unwrap();
            let open = std::fs::File::open(&file).unwrap();
            let mut entries = Entries::default();
            entries.add(file.clone(), &open.metadata().unwrap(), 0);
            // The number that the kernel gives is then not a known number.
            entries.inodes.clear();
            entries.stat_all = true;
            let root = Path::new("/proc/self");
            let entry = open_file(&entries, root, soon()).unwrap();
            assert_eq!(entry.unwrap().0, file);
            let line = format!("7f0-7f1 r--s 00000000 ff:ff 1       {}", file.display());
            let entry = mapped_file(&entries, root, line.as_bytes(), soon()).unwrap();
            assert_eq!(entry.unwrap().0, file);
        }

        #[test]
        fn the_loops_in_one_process_stop_at_the_deadline() {
            let entries = Entries::default();
            let root = Path::new("/proc/self");
            let error = open_file(&entries, root, Instant::now()).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            let maps = std::fs::read(root.join("maps")).unwrap();
            let error = mapped_file(&entries, root, &maps, Instant::now())
                .err()
                .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }

        #[test]
        fn a_scan_stops_at_its_deadline() {
            let error = find_user(&Entries::default(), Instant::now())
                .err()
                .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }

        #[test]
        fn fdinfo_without_an_inode_number_is_accepted() {
            assert_eq!(inode_of(b"pos:\t0\nflags:\t0100000\nino:\t42\n"), Some(42));
            assert_eq!(inode_of(b"pos:\t0\nflags:\t0100000\n"), None);
        }

        #[test]
        fn companions_are_the_other_files_of_the_database() {
            let names = |path: &str| {
                companions(Path::new(path))
                    .into_iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                names("/t/x.db"),
                ["/t/x.db-wal", "/t/x.db-shm", "/t/x.db-journal"]
            );
            assert_eq!(
                names("/t/x.db-shm"),
                ["/t/x.db", "/t/x.db-wal", "/t/x.db-journal"]
            );
        }

        /// The device number in `maps` is different from stat on btrfs.
        #[test]
        fn a_mapping_with_a_different_device_number_is_found_by_its_path() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("x y.db");
            std::fs::write(&file, "x").unwrap();
            let metadata = std::fs::metadata(&file).unwrap();
            let mut entries = Entries::default();
            entries.add(file.clone(), &metadata, 0);
            let root = Path::new("/proc/self");
            let line = |inode: u64, path: &Path| {
                format!(
                    "7f0-7f1 r--s 00000000 ff:ff {inode}       {}",
                    path.display()
                )
            };
            let found = |line: String| {
                mapped_file(&entries, root, line.as_bytes(), soon())
                    .unwrap()
                    .is_some()
            };
            assert!(found(line(metadata.ino(), &file)));
            assert!(!found(line(metadata.ino(), Path::new("/proc/self/exe"))));
            assert!(!found(line(metadata.ino() + 1, &file)));
            assert!(!found("7f0-7f1 rw-p 00000000 00:00 0".into()));
        }

        #[test]
        fn a_lock_counts_only_for_a_process_that_was_not_examined() {
            let mut entries = Entries::default();
            let path = PathBuf::from("/t/x.db-shm");
            entries.inodes.insert(42);
            entries.by_identity.insert((7, 42), (path.clone(), 3));
            let holder = |locks: &str| {
                lock_holder(&entries, &HashSet::from([10]), locks)
                    .map(|(pid, path, target, _)| (pid, path, target))
            };
            let line = |pid: &str, file: &str| {
                format!("9: FLOCK  ADVISORY  WRITE 11 00:23:5 0 EOF\n1: POSIX  ADVISORY  READ {pid} {file} 128 128\n")
            };
            assert_eq!(holder(&line("20", "00:23:42")), Some((20, path.clone(), 3)));
            assert_eq!(holder(&line("10", "00:23:42")), None);
            assert_eq!(holder(&line("20", "00:23:43")), None);
            // A process that waits for a lock has the file open too.
            let waits = "1: -> POSIX  ADVISORY  WRITE 20 fd:01:42 0 EOF\n";
            assert_eq!(holder(waits), Some((20, path, 3)));
            // The kernel names no process for a lock of an open file description.
            assert_eq!(holder(&line("-1", "00:23:42")), None);
        }

        #[test]
        fn only_a_process_that_cannot_be_examined_is_ignored() {
            for code in [libc::EACCES, libc::EPERM, libc::ENOENT, libc::ESRCH] {
                let error = io::Error::from_raw_os_error(code);
                assert!(readable::<()>(Err(error)).unwrap().is_none());
            }
            let full = io::Error::from_raw_os_error(libc::EMFILE);
            assert!(readable::<()>(Err(full)).is_err());
        }

        /// Prints the time of one scan. The limit is wide, because a test host
        /// can be busy.
        #[test]
        fn a_scan_of_all_processes_is_fast() {
            let started = std::time::Instant::now();
            let user = find_user(&Entries::default(), soon()).unwrap();
            let elapsed = started.elapsed();
            assert!(user.is_none());
            eprintln!("scan of /proc: {elapsed:?}");
            assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        }
    }
}

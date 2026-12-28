//! Short, private scratch paths leave room for pathname-based Unix sockets.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions, ReadDir};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub(super) use crate::task_temp_reads::is_managed;
use crate::task_temp_reads::{
    managed_temp_root, provider_root, provider_root_in, scratch_parents, task_name, ScratchParents,
};
const SWEEP_BUDGET: usize = 128;
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const UNKNOWN_ORPHAN_AFTER: Duration = STALE_AFTER.saturating_mul(7);

/// Provider preflights have their own namespace so restart cleanup can inspect
/// process identities without changing ordinary task scratch retention.
pub(crate) fn create_provider_layout() -> io::Result<PathBuf> {
    Parent::open(managed_temp_root())?;
    let parent = Parent::open(&provider_root())?;
    let identity = crate::bash_background::process::ProcessIdentity::of(std::process::id())
        .ok_or_else(|| io::Error::other("process start time unavailable"))?;
    let path = parent.allocate(Path::new(""))?;
    let owner = parent.path.join(format!(
        "{}.owner",
        path.file_name().unwrap().to_string_lossy()
    ));
    let result = OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(owner)
        .and_then(|mut file| file.write_all(&serde_json::to_vec(&identity)?));
    if let Err(error) = result {
        let _ = remove_provider_layout(&path);
        return Err(error);
    }
    Ok(path)
}

pub(crate) fn remove_provider_layout(path: &Path) -> io::Result<()> {
    if path.parent() == Some(provider_root().as_path())
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(task_name)
    {
        Parent::open(&provider_root())?.remove(path.file_name().unwrap().to_str().unwrap())?;
    }
    Ok(())
}

pub(crate) fn sweep_provider_layouts() -> io::Result<()> {
    sweep_provider_layouts_in(scratch_parents())
}

/// Clean the layouts in every scratch parent of this account, then drop the
/// parent of earlier versions if that emptied it. This also runs at startup,
/// so an old parent with nothing left in it goes without waiting for a command.
fn sweep_provider_layouts_in(parents: &ScratchParents) -> io::Result<()> {
    let mut result = Ok(());
    for root in parents.all() {
        let swept = match Parent::open_existing(&provider_root_in(&root), parents) {
            Ok(parent) => sweep_provider_layouts_at(&parent),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
        result = result.and(swept);
    }
    retire_previous(parents);
    result
}

/// Remove the parent of earlier versions once no command uses it. Anything
/// still inside keeps it for a later call. Failing to clean it up must never
/// stop a command, so nothing is reported.
fn retire_previous(parents: &ScratchParents) {
    let Some(path) = parents.previous() else {
        return;
    };
    if Parent::open_existing(&path, parents).is_ok() {
        let _ = crate::gh_shim_worker_endpoints::retire_namespace(&path);
        let _ = fs::remove_dir(provider_root_in(&path));
    }
    // Refused by the kernel unless the folder is empty.
    let _ = fs::remove_dir(&path);
}

fn sweep_provider_layouts_at(parent: &Parent) -> io::Result<()> {
    use crate::bash_background::process::ProcessIdentity;
    parent.verify_identity()?;
    for entry in fs::read_dir(&parent.path)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| task_name(name)) else {
            continue;
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
            continue;
        }
        let owner = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(parent.path.join(format!("{name}.owner")));
        let Some(owner) = owner
            .ok()
            .and_then(|file| serde_json::from_reader::<_, ProcessIdentity>(file.take(1024)).ok())
        else {
            continue;
        };
        let stale = match ProcessIdentity::of(owner.pid) {
            Some(current) => !owner.same_process(&current),
            None => !crate::fs_lock::process_alive(owner.pid),
        };
        if stale {
            parent.remove(name)?;
        }
    }
    Ok(())
}

struct Parent {
    file: File,
    path: PathBuf,
}

impl Parent {
    /// Open a parent this version allocates in, making it if it is missing.
    fn open(path: &Path) -> io::Result<Self> {
        Self::open_for(path, scratch_parents())
    }

    fn open_for(path: &Path, account: &ScratchParents) -> io::Result<Self> {
        let base = open_dir(path.parent().unwrap())?;
        let name = CString::new(path.file_name().unwrap().as_encoded_bytes())?;
        if unsafe { libc::mkdirat(base.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        Self::open_existing(path, account).map_err(|error| {
            // Anyone may make a folder in the shared temp folder, so this name
            // can be taken or be a trap. Say who holds it, and never fall back
            // to another name, which could be prepared just as well.
            let Ok(found) = fs::symlink_metadata(path) else {
                return error;
            };
            let owner = account.owner_of(path, &found);
            if check_private_dir(&found, owner, account.uid()).is_ok() {
                return error;
            }
            crate::slog_warn!(
                "task temp parent {} can't be used: it is a {} owned by uid {owner} with mode {:04o}, and AFT needs a real folder owned by uid {} with mode 0700",
                path.display(),
                if found.is_dir() {
                    "folder"
                } else if found.file_type().is_symlink() {
                    "link"
                } else {
                    "file"
                },
                found.mode() & 0o7777,
                account.uid()
            );
            not_private()
        })
    }

    /// Open a parent only if it is there already.
    fn open_existing(path: &Path, account: &ScratchParents) -> io::Result<Self> {
        let base = open_dir(path.parent().unwrap())?;
        let name = CString::new(path.file_name().unwrap().as_encoded_bytes())?;
        // O_NOFOLLOW plus fstat checks the opened object, not a racy path stat.
        let file = open_dir_at(&base, &name)?;
        let metadata = file.metadata()?;
        check_private_dir(&metadata, account.owner_of(path, &metadata), account.uid())?;
        Ok(Self {
            file,
            path: path.to_owned(),
        })
    }

    fn verify_identity(&self) -> io::Result<()> {
        let current = open_dir(&self.path)?.metadata()?;
        let held = self.file.metadata()?;
        if current.dev() != held.dev() || current.ino() != held.ino() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "task temp parent changed",
            ));
        }
        Ok(())
    }

    fn allocate(&self, task_io: &Path) -> io::Result<PathBuf> {
        for _ in 0..32 {
            let mut random = [0u8; 6];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            let name = super::hex_bytes(&random);
            let c_name = CString::new(name.as_str())?;
            if unsafe { libc::mkdirat(self.file.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(error);
            }
            let child = open_dir_at(&self.file, &c_name)?;
            validate_private_dir(&child, unsafe { libc::geteuid() })?;
            self.verify_identity()?;
            let path = self.path.join(&name);
            // Keep the association outside the child-writable directory. A
            // crashed setup can be reclaimed after its IO bundle disappears.
            let result = (|| {
                let mut owner = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(self.path.join(format!("{name}.owner")))?;
                owner.write_all(task_io.as_os_str().as_encoded_bytes())
            })();
            if let Err(error) = result {
                let _ = fs::remove_dir(&path);
                return Err(error);
            }
            return Ok(path);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "task temp collision limit",
        ))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        use crate::bash_background::persistence::{remove_directory_tree_at, PinnedDir};
        self.verify_identity()?;
        // The command's TMPDIR may hold directories it made read-only (Go's
        // module cache, tests that `chmod -w` a fixture). The pinned removal
        // restores owner access to those without following symlinks, where
        // `fs::remove_dir_all` stopped with "Permission denied" and left the
        // task bundle undeletable.
        let parent = PinnedDir::open(&self.path)?;
        let held = self.file.metadata()?;
        if parent.directory_identity()? != (held.dev(), held.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "task temp parent changed",
            ));
        }
        match remove_directory_tree_at(&parent, std::ffi::OsStr::new(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        remove_if_present(&self.path.join(format!("{name}.owner")))
    }
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn open_dir_at(parent: &File, name: &CString) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn validate_private_dir(file: &File, uid: u32) -> io::Result<()> {
    let metadata = file.metadata()?;
    check_private_dir(&metadata, metadata.uid(), uid)
}

fn check_private_dir(metadata: &fs::Metadata, owner: u32, uid: u32) -> io::Result<()> {
    if !metadata.is_dir() || owner != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(not_private());
    }
    Ok(())
}

fn not_private() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "task temp directory must be owned by the current user with mode 0700",
    )
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[derive(Default)]
struct LaunchSweep {
    cursor: Option<ReadDir>,
    previous: Option<ReadDir>,
    next: Option<Instant>,
}

impl LaunchSweep {
    fn run(
        &mut self,
        parent: &Parent,
        account: &ScratchParents,
        now: SystemTime,
        tick: Instant,
    ) -> io::Result<usize> {
        if self.next.is_some_and(|next| tick < next) {
            return Ok(0);
        }
        // Scratch must be a day old before it can be stale. Rechecking active
        // directories on every command adds launch work without freeing space.
        self.next = tick.checked_add(SWEEP_INTERVAL);
        let previous = account
            .previous()
            .and_then(|path| Parent::open_existing(&path, account).ok());
        if let Some(previous) = previous {
            let _ = sweep_stale(&previous, &mut self.previous, now);
        } else {
            self.previous = None;
        }
        retire_previous(account);
        sweep_stale(parent, &mut self.cursor, now)
    }
}

pub(super) fn create(task_io: &Path) -> io::Result<PathBuf> {
    static SWEEP: OnceLock<Mutex<LaunchSweep>> = OnceLock::new();
    create_in(
        scratch_parents(),
        SWEEP.get_or_init(Default::default),
        task_io,
    )
}

fn create_in(
    account: &ScratchParents,
    sweep: &Mutex<LaunchSweep>,
    task_io: &Path,
) -> io::Result<PathBuf> {
    let root = account.current();
    let providers = provider_root_in(&root);
    if let Ok(relative) = task_io.strip_prefix(&providers) {
        if let Some(name) = relative
            .components()
            .next()
            .and_then(|name| name.as_os_str().to_str())
            .filter(|name| task_name(name))
        {
            return Parent::open_for(&providers.join(name), account)?.allocate(task_io);
        }
    }
    let parent = Parent::open_for(&root, account)?;
    if let Ok(mut sweep) = sweep.lock() {
        // A failed maintenance pass must not prevent a fresh task from starting.
        let _ = sweep.run(&parent, account, SystemTime::now(), Instant::now());
    }
    parent.allocate(task_io)
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    remove_in(scratch_parents(), path)
}

fn remove_in(account: &ScratchParents, path: &Path) -> io::Result<()> {
    if !account.is_task_dir(path) {
        return Ok(());
    }
    let parent = match Parent::open_existing(path.parent().unwrap(), account) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    parent.remove(path.file_name().unwrap().to_str().unwrap())?;
    if path.starts_with(account.current()) {
        return Ok(());
    }
    retire_previous(account);
    Ok(())
}

fn sweep_stale(
    parent: &Parent,
    cursor: &mut Option<ReadDir>,
    now: SystemTime,
) -> io::Result<usize> {
    parent.verify_identity()?;
    if cursor.is_none() {
        *cursor = Some(fs::read_dir(&parent.path)?);
    }
    let mut inspected = 0;
    // Advance the live iterator, rather than collecting the entire shared root
    // before applying the budget. Retained entries are revisited next cycle.
    for _ in 0..SWEEP_BUDGET {
        let Some(entry) = cursor.as_mut().unwrap().next() else {
            *cursor = None;
            break;
        };
        inspected += 1;
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let task = name.strip_suffix(".owner").unwrap_or(name);
        if !task_name(task) {
            continue;
        }
        let scratch = parent.path.join(task);
        // When the directory exists, age the directory, not its owner file:
        // the command may have written scratch more recently than launch.
        let metadata = match fs::symlink_metadata(&scratch) {
            Ok(_) if name != task => continue,
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound && name != task => {
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                metadata
            }
            Err(_) => continue,
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if metadata.file_type().is_symlink()
            || metadata.uid() != unsafe { libc::geteuid() }
            || age < STALE_AFTER
        {
            continue;
        }
        let owner_path = parent.path.join(format!("{task}.owner"));
        if may_remove_stale(&scratch, &owner_path, age, now) {
            let _ = parent.remove(task);
        }
    }
    Ok(inspected)
}

fn may_remove_stale(scratch: &Path, owner_path: &Path, age: Duration, now: SystemTime) -> bool {
    use crate::bash_background::persistence::{read_task, task_temp_quiescent};
    use crate::process_identity::ProcessLiveness;
    use std::os::unix::ffi::OsStringExt;

    const MAX_OWNER_BYTES: u64 = 16 * 1024;
    let owner = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(owner_path);
    let io_path = owner.ok().and_then(|file| {
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_OWNER_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_OWNER_BYTES {
            return None;
        }
        let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        path.is_absolute().then_some(path)
    });
    let orphan = io_path.as_ref().is_none_or(|path| {
        matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
    });
    let fallback = orphan && age >= UNKNOWN_ORPHAN_AFTER;
    // Losing the I/O directory need not lose its sibling control record.
    let bundle = io_path.as_deref().and_then(Path::parent);
    let record = bundle
        .and_then(|bundle| read_task(&bundle.join("control/metadata.json")).ok())
        .filter(|record| record.sandbox_temp_dir.as_deref() == Some(scratch));

    #[cfg(target_os = "linux")]
    let scope_liveness = bundle
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map_or(ProcessLiveness::Unknown, |task_id| {
            let cgroup = record
                .as_ref()
                .and_then(|record| record.memory_policy.as_ref())
                .and_then(|policy| policy.cgroup.as_deref());
            crate::bash_background::task_scope::scratch_scope_liveness(task_id, cgroup)
        });
    #[cfg(target_os = "linux")]
    if scope_liveness == ProcessLiveness::Alive {
        return false;
    }

    let Some(record) = record else {
        return fallback;
    };
    if record.is_terminal() {
        // An old directory may belong to a command that only just exited.
        let finished = SystemTime::UNIX_EPOCH
            + Duration::from_millis(record.finished_at.unwrap_or(record.started_at));
        if now.duration_since(finished).unwrap_or_default() < STALE_AFTER {
            return false;
        }
        if task_temp_quiescent(&record) {
            #[cfg(target_os = "linux")]
            if record.task_scope_runtime_ms.is_some() && scope_liveness == ProcessLiveness::Unknown
            {
                return fallback;
            }
            return true;
        }
    }

    // With no I/O bundle, only fall back to age when neither the recorded
    // child nor its process group still gives positive evidence of activity.
    fallback
        && !record.child_pid.is_some_and(|pid| {
            crate::bash_background::process::recorded_process_liveness(pid, record.started_at)
                == ProcessLiveness::Alive
        })
        && !record.pgid.filter(|&pgid| pgid > 0).is_some_and(|pgid| {
            (unsafe { libc::killpg(pgid, 0) }) == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        })
}

#[cfg(test)]
#[test]
#[ignore = "measurement; print allocation and launch-time sweep costs on a private scratch root"]
fn shell_cpu_task_temp_measurement() {
    for count in [0, 16, 128, 512] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("scratch");
        let parent = Parent::open(&root).unwrap();
        let io = fixture.path().join("io");
        fs::create_dir(&io).unwrap();
        for _ in 0..count {
            parent.allocate(&io).unwrap();
        }
        let mut sweep = LaunchSweep::default();
        let mut sweep_wall = Duration::ZERO;
        let mut allocate_wall = Duration::ZERO;
        let mut entries = 0;
        const CALLS: u32 = 200;
        let account = ScratchParents::below(fixture.path());
        for _ in 0..CALLS {
            let start = Instant::now();
            let parent = Parent::open(&root).unwrap();
            entries += sweep
                .run(&parent, &account, SystemTime::now(), start)
                .unwrap();
            sweep_wall += start.elapsed();
            let start = Instant::now();
            let temp = parent.allocate(&io).unwrap();
            allocate_wall += start.elapsed();
            parent
                .remove(temp.file_name().unwrap().to_str().unwrap())
                .unwrap();
        }
        let micros = |duration: Duration| duration.as_secs_f64() * 1e6 / f64::from(CALLS);
        eprintln!("SHELL_CPU task_temp active={count} entries/call={:.2} open_and_sweep_us/call={:.2} allocate_us/call={:.2}", entries as f64 / f64::from(CALLS), micros(sweep_wall), micros(allocate_wall));
    }
}

#[cfg(test)]
#[test]
fn task_temp_resumes_stale_sweep_only_after_one_minute() {
    let fixture = tempfile::tempdir().unwrap();
    let parent = Parent::open(&fixture.path().join("scratch")).unwrap();
    let account = ScratchParents::below(fixture.path());
    let mut sweep = LaunchSweep::default();
    let now = SystemTime::now() + UNKNOWN_ORPHAN_AFTER * 2;
    let tick = Instant::now();
    let first = parent
        .allocate(&fixture.path().join("missing-first-io"))
        .unwrap();
    assert!(sweep.run(&parent, &account, now, tick).unwrap() > 0);
    assert!(!first.exists());

    let second = parent
        .allocate(&fixture.path().join("missing-second-io"))
        .unwrap();
    let second_pass = Duration::from_secs(59);
    assert_eq!(
        sweep
            .run(&parent, &account, now + second_pass, tick + second_pass)
            .unwrap(),
        0
    );
    assert!(second.exists());

    let next_minute = Duration::from_secs(60);
    assert!(
        sweep
            .run(&parent, &account, now + next_minute, tick + next_minute)
            .unwrap()
            > 0
    );
    assert!(!second.exists());
}

#[cfg(test)]
#[path = "task_temp_account_tests.rs"]
mod account_tests;

#[cfg(test)]
mod tests {
    fn provider_layout_with_owner(
        parent: &Parent,
        identity: &crate::process_identity::ProcessIdentity,
    ) -> PathBuf {
        let path = parent.allocate(Path::new("")).unwrap();
        fs::write(
            parent.path.join(format!(
                "{}.owner",
                path.file_name().unwrap().to_string_lossy()
            )),
            serde_json::to_vec(identity).unwrap(),
        )
        .unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clock_step_preserves_live_provider_layout_but_not_reused_pid() {
        use crate::process_identity::{with_linux_boot_time_for_test, ProcessIdentity};
        let fixture = tempfile::tempdir().unwrap();
        let parent = Parent::open(&fixture.path().join("env-provider")).unwrap();
        let pid = std::process::id();
        let saved = with_linux_boot_time_for_test(100, || ProcessIdentity::of(pid).unwrap());
        let live = provider_layout_with_owner(&parent, &saved);
        let legacy = provider_layout_with_owner(
            &parent,
            &ProcessIdentity::from_epoch(pid, saved.started_at_ms),
        );
        with_linux_boot_time_for_test(200, || {
            let mut current = ProcessIdentity::of(pid).unwrap();
            assert_ne!(saved.started_at_ms, current.started_at_ms);
            current.native_birth.as_mut().unwrap().start_ticks += 1;
            let reused = provider_layout_with_owner(&parent, &current);
            sweep_provider_layouts_at(&parent).unwrap();
            assert!(
                live.is_dir(),
                "the clock step did not change the scratch owner"
            );
            assert!(!legacy.exists(), "legacy records require exact epoch");
            assert!(!reused.exists(), "matching epoch must not hide PID reuse");
        });
    }

    #[test]
    fn native_birth_fields_round_trip_and_legacy_provider_owner_remains_readable() {
        use crate::bash_background::process::ProcessIdentity;
        let json = br#"{"pid":42,"started_at_ms":12345,"boot_id":"boot","start_ticks":27}"#;
        let decoded: ProcessIdentity = serde_json::from_reader(&json[..]).unwrap();
        assert_eq!((decoded.pid, decoded.started_at_ms), (42, 12345));
        assert_eq!(serde_json::to_value(decoded).unwrap()["start_ticks"], 27);
        let old = serde_json::json!({"pid": 42, "started_at_ms": 12345});
        let decoded: ProcessIdentity = serde_json::from_value(old.clone()).unwrap();
        assert!(decoded.native_birth.is_none());
        assert_eq!(serde_json::to_value(decoded).unwrap(), old);
    }

    #[test]
    fn shell_env_provider_sweep_reclaims_dead_and_reused_owners_only() {
        use crate::bash_background::process::ProcessIdentity;
        let fixture = tempfile::tempdir().unwrap();
        let parent = Parent::open(&fixture.path().join("env-provider")).unwrap();
        let live = ProcessIdentity::of(std::process::id()).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead = ProcessIdentity::from_epoch(child.id(), 0);
        child.wait().unwrap();
        let reused = ProcessIdentity::from_epoch(live.pid, live.started_at_ms + 1);
        let paths = [dead, reused, live].map(|owner| provider_layout_with_owner(&parent, &owner));
        let ordinary = Parent::open(&fixture.path().join("ordinary"))
            .unwrap()
            .allocate(Path::new(""))
            .unwrap();
        sweep_provider_layouts_at(&parent).unwrap();
        assert!(!paths[0].exists(), "dead owner must be reclaimed");
        assert!(
            !paths[1].exists(),
            "pid reuse must not preserve old scratch"
        );
        assert!(paths[2].exists(), "another live owner must be left alone");
        assert!(
            ordinary.exists(),
            "ordinary task scratch is outside the provider sweep"
        );
    }
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn sandbox_task_temp_parent_refuses_symlinks_modes_and_foreign_owners() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("aft-w");
        symlink(root.path(), &path).unwrap();
        assert!(Parent::open(&path).is_err());
        fs::remove_file(&path).unwrap();
        let parent = Parent::open(&path).unwrap();
        assert_eq!(parent.file.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(
            validate_private_dir(&parent.file, unsafe { libc::geteuid() }.wrapping_add(1)).is_err()
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Parent::open(&path).is_err());
    }

    #[test]
    fn sandbox_task_temp_creation_is_private_unique_and_cleanup_removes_owner() {
        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("aft-w")).unwrap();
        let first = parent.allocate(root.path()).unwrap();
        let second = parent.allocate(root.path()).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::metadata(&first).unwrap().mode() & 0o777, 0o700);
        fs::write(first.join("scratch"), "data").unwrap();
        parent
            .remove(first.file_name().unwrap().to_str().unwrap())
            .unwrap();
        assert!(!first.exists());
        assert!(second.is_dir());
        parent
            .remove(second.file_name().unwrap().to_str().unwrap())
            .unwrap();
        assert_eq!(fs::read_dir(&parent.path).unwrap().count(), 0);
    }

    #[test]
    fn sandbox_task_temp_cleanup_removes_read_only_trees_without_following_links() {
        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("aft-w")).unwrap();
        let scratch = parent.allocate(root.path()).unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "outside").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
        // Go's module cache marks every directory read-only; a test that
        // `chmod 000`s a fixture and crashes leaves a directory with no
        // owner access at all.
        let module = scratch.join("go/pkg/mod/example.com/mod@v1");
        fs::create_dir_all(&module).unwrap();
        fs::write(module.join("go.mod"), "module example.com/mod").unwrap();
        symlink(&outside, module.join("outside-link")).unwrap();
        let fixture = scratch.join("fixture");
        fs::create_dir(&fixture).unwrap();
        fs::write(fixture.join("data"), "data").unwrap();
        for directory in module.ancestors().take(5) {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).unwrap();
        }
        fs::set_permissions(&fixture, fs::Permissions::from_mode(0o000)).unwrap();

        parent
            .remove(scratch.file_name().unwrap().to_str().unwrap())
            .unwrap();

        assert!(!scratch.exists());
        assert!(!scratch.with_extension("owner").exists());
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "outside");
        assert_eq!(
            fs::metadata(&outside).unwrap().mode() & 0o7777,
            0o500,
            "a symlink target's permissions were changed"
        );
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn sandbox_task_temp_sweep_keeps_just_finished_old_scratch() {
        use crate::bash_background::{persistence, BgTaskStatus};
        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("aft-w")).unwrap();
        let paths =
            persistence::create_task_layout(root.path(), "session", "bash-0000000000000001")
                .unwrap()
                .paths;
        fs::create_dir_all(&paths.io_dir).unwrap();
        let scratch = parent.allocate(&paths.io_dir).unwrap();
        let now = SystemTime::now();
        let old = filetime::FileTime::from_system_time(now - STALE_AFTER - Duration::from_secs(1));
        filetime::set_file_mtime(&scratch, old).unwrap();
        filetime::set_file_mtime(scratch.with_extension("owner"), old).unwrap();
        let mut metadata = persistence::PersistedTask::starting(
            paths.task_id.clone(),
            "session".into(),
            "true".into(),
            root.path().into(),
            None,
            None,
            false,
            false,
        );
        metadata.sandbox_temp_dir = Some(scratch.clone());
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        persistence::write_task(&paths.json, &metadata).unwrap();
        let mut cursor = None;
        sweep_stale(&parent, &mut cursor, SystemTime::now()).unwrap();
        assert!(
            scratch.is_dir(),
            "just-finished task lost its launch sandbox"
        );
        cursor = None;
        sweep_stale(
            &parent,
            &mut cursor,
            SystemTime::now() + STALE_AFTER + Duration::from_secs(1),
        )
        .unwrap();
        assert!(!scratch.exists(), "stale terminal task scratch was leaked");
        assert!(!scratch.with_extension("owner").exists());
    }

    #[test]
    fn sandbox_task_temp_sweep_checks_process_record_even_without_io() {
        use crate::bash_background::{persistence, BgTaskStatus};
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};

        struct Running(Child);
        impl Drop for Running {
            fn drop(&mut self) {
                drop(self.0.stdin.take());
                let _ = self.0.wait();
            }
        }

        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("scratch")).unwrap();
        let paths =
            persistence::create_task_layout(root.path(), "session", "bash-0000000000000001")
                .unwrap()
                .paths;
        let scratch = parent.allocate(&paths.io_dir).unwrap();
        let mut metadata = persistence::PersistedTask::starting(
            paths.task_id.clone(),
            "session".into(),
            "read hold".into(),
            root.path().into(),
            None,
            None,
            false,
            false,
        );
        let child = Running(
            Command::new("/bin/sh")
                .args(["-c", "read hold"])
                .stdin(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        metadata.sandbox_temp_dir = Some(scratch.clone());
        metadata.mark_running(child.0.id(), child.0.id() as i32);
        persistence::write_task(&paths.json, &metadata).unwrap();
        fs::remove_dir(&paths.io_dir).unwrap();
        let later = SystemTime::now() + UNKNOWN_ORPHAN_AFTER + Duration::from_secs(1);
        sweep_stale(&parent, &mut None, later).unwrap();
        assert!(scratch.is_dir(), "a live process lost its scratch");

        drop(child);
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        persistence::write_task(&paths.json, &metadata).unwrap();
        sweep_stale(&parent, &mut None, later).unwrap();
        assert!(!scratch.exists(), "a stopped process kept stale scratch");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_task_temp_sweep_keeps_populated_scope_without_bundle() {
        use crate::bash_background::task_scope::{scope_unit, with_local_recovery_mount_for_test};

        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("scratch")).unwrap();
        let id = "bash-0000000000000001";
        let scratch = parent.allocate(&root.path().join(id).join("io")).unwrap();
        let manager = root
            .path()
            .join(format!("user@{}.service", unsafe { libc::geteuid() }));
        let cgroup = manager.join("aft.slice").join(scope_unit(id).unwrap());
        fs::create_dir_all(&cgroup).unwrap();
        let events = cgroup.join("cgroup.events");
        let now = SystemTime::now();
        with_local_recovery_mount_for_test(
            manager.join("daemon.scope"),
            root.path().into(),
            || {
                fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
                sweep_stale(&parent, &mut None, now + UNKNOWN_ORPHAN_AFTER * 2).unwrap();
                assert!(scratch.is_dir());
                fs::remove_file(events).unwrap();
                sweep_stale(&parent, &mut None, now + STALE_AFTER * 2).unwrap();
                assert!(scratch.is_dir(), "no readable scope is not proof of death");
                sweep_stale(&parent, &mut None, now + UNKNOWN_ORPHAN_AFTER * 2).unwrap();
                assert!(!scratch.exists());
            },
        );
    }

    #[test]
    fn sandbox_task_temp_sweep_reclaims_terminal_records_from_older_cards() {
        use crate::bash_background::{persistence, BgTaskStatus};
        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("aft-w")).unwrap();
        let mut kept = Vec::new();
        for (number, status) in [
            BgTaskStatus::Completed,
            BgTaskStatus::Failed,
            BgTaskStatus::TimedOut,
            BgTaskStatus::Killed,
            BgTaskStatus::Running,
            BgTaskStatus::Completed,
            BgTaskStatus::Completed,
        ]
        .into_iter()
        .enumerate()
        {
            let paths = persistence::create_task_layout(
                root.path(),
                "older-card",
                &format!("bash-{number:016x}"),
            )
            .unwrap()
            .paths;
            fs::create_dir_all(&paths.io_dir).unwrap();
            let path = parent.allocate(&paths.io_dir).unwrap();
            let mut metadata = persistence::PersistedTask::starting(
                paths.task_id.clone(),
                "older-card".into(),
                "true".into(),
                root.path().into(),
                None,
                None,
                false,
                false,
            );
            metadata.status = status;
            metadata.sandbox_temp_dir = Some(path.clone());
            if number == 5 {
                metadata.child_pid = Some(std::process::id());
                metadata.pgid = Some(unsafe { libc::getpgrp() });
                metadata.live_descendants = Some(Vec::new());
            }
            persistence::write_task(&paths.json, &metadata).unwrap();
            if number == 6 {
                fs::write(&paths.json, b"unreadable record").unwrap();
            }
            kept.push((path, number < 4));
        }
        let mut cursor = None;
        sweep_stale(
            &parent,
            &mut cursor,
            SystemTime::now() + STALE_AFTER + Duration::from_secs(1),
        )
        .unwrap();
        for (path, terminal) in kept {
            assert_eq!(
                path.exists(),
                !terminal,
                "terminal={terminal}: {}",
                path.display()
            );
        }
    }

    #[test]
    fn sandbox_task_temp_sweep_is_bounded_resumable_and_preserves_live_bundles() {
        let root = tempfile::tempdir().unwrap();
        let parent = Parent::open(&root.path().join("aft-w")).unwrap();
        let live = parent.allocate(root.path()).unwrap();
        let missing = root.path().join("missing-io");
        for _ in 0..SWEEP_BUDGET + 2 {
            parent.allocate(&missing).unwrap();
        }
        let orphan = parent.path.join("000000000000");
        fs::create_dir(&orphan).unwrap();
        fs::set_permissions(&orphan, fs::Permissions::from_mode(0o700)).unwrap();
        let torn = parent.allocate(&missing).unwrap();
        fs::write(torn.with_extension("owner"), b"").unwrap();
        let fresh = SystemTime::now();
        let mut cursor = None;
        assert_eq!(
            sweep_stale(&parent, &mut cursor, fresh).unwrap(),
            SWEEP_BUDGET
        );
        assert!(orphan.exists());
        cursor = None;
        let uncertain = fresh + STALE_AFTER + Duration::from_secs(1);
        loop {
            assert!(sweep_stale(&parent, &mut cursor, uncertain).unwrap() <= SWEEP_BUDGET);
            if cursor.is_none() {
                break;
            }
        }
        assert!(orphan.is_dir());
        assert!(torn.is_dir());
        let future = fresh + UNKNOWN_ORPHAN_AFTER + Duration::from_secs(1);
        assert_eq!(
            sweep_stale(&parent, &mut cursor, future).unwrap(),
            SWEEP_BUDGET
        );
        assert!(cursor.is_some());
        while cursor.is_some() {
            assert!(sweep_stale(&parent, &mut cursor, future).unwrap() <= SWEEP_BUDGET);
        }
        assert!(live.is_dir());
        assert!(!orphan.exists());
        assert!(!torn.exists());
        assert_eq!(fs::read_dir(&parent.path).unwrap().count(), 2);
    }
}

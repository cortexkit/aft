use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn kill(cgroup: &Path) -> io::Result<()> {
    kill_with(cgroup, |file| file.write_all(b"1"))
}

/// Fault seams for the scope listing and pidfds, for tests on this thread.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ListingFaults {
    /// Fail every `pidfd_open` with this errno (EMFILE: no descriptors left).
    pub pidfd_errno: Option<i32>,
    /// Answer `pidfd_open` for a process that is gone with this errno instead
    /// of ESRCH (EINVAL: an older kernel asked about a reaped group leader).
    pub gone_errno: Option<i32>,
    /// Refuse every `pidfd_send_signal` with this errno (EPERM: a sandbox that
    /// lets AFT open a pidfd but not signal through it).
    pub signal_errno: Option<i32>,
    /// Fail walking a cgroup's child directories.
    pub walk_error: bool,
    /// Listings to return instead of reading `cgroup.procs`, in order; the
    /// last one repeats.
    pub listings: std::collections::VecDeque<Vec<u32>>,
    /// Processes `cgroup.procs` lists for as long as each one runs, as the
    /// kernel does.
    pub running_members: Option<Vec<u32>>,
    /// Processes whose `/proc/<pid>/cgroup` names the scope, for a scope whose
    /// folder is missing.
    pub proc_members: Option<Vec<u32>>,
}

#[cfg(test)]
thread_local! {
    static LISTING_FAULTS: std::cell::RefCell<ListingFaults> = std::cell::RefCell::new(ListingFaults::default());
}

#[cfg(test)]
pub(crate) fn with_listing_faults_for_test<T>(faults: ListingFaults, run: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            LISTING_FAULTS.with(|slot| *slot.borrow_mut() = ListingFaults::default());
        }
    }
    LISTING_FAULTS.with(|slot| *slot.borrow_mut() = faults);
    let _restore = Restore;
    run()
}

#[cfg(test)]
fn still_running(pids: &[u32]) -> Vec<u32> {
    pids.iter()
        .copied()
        .filter(|pid| !super::super::process::has_exited(*pid))
        .collect()
}

/// Whether AFT can see cgroups under the paths it builds for them: a cgroup v2
/// hierarchy is mounted at `/sys/fs/cgroup` and holds AFT's own cgroup.
fn cgroup_paths_visible() -> bool {
    super::local_cgroup_mount().is_some()
        && super::current_cgroup(std::process::id())
            .is_some_and(|own| matches!(own.try_exists(), Ok(true)))
}

/// The running processes that `/proc` places in `cgroup` or below it, for a
/// cgroup whose folder is missing. The folder of a scope that has ended is
/// removed, but the folder is also missing while the scope still runs when the
/// v2 hierarchy is mounted elsewhere: a hybrid hierarchy (Ubuntu 20.04) has it
/// at `/sys/fs/cgroup/unified`. So only the processes can tell the two apart.
/// A walk that finds none is repeated, because a process can fork and exit
/// while the walk runs.
pub(super) fn processes_naming(cgroup: &Path) -> io::Result<Vec<u32>> {
    #[cfg(test)]
    if let Some(pids) = LISTING_FAULTS.with(|slot| slot.borrow().proc_members.clone()) {
        return Ok(still_running(&pids));
    }
    let pids = walk_processes_naming(cgroup)?;
    if pids.is_empty() {
        return walk_processes_naming(cgroup);
    }
    Ok(pids)
}

fn walk_processes_naming(cgroup: &Path) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        match std::fs::read_to_string(format!("/proc/{pid}/cgroup")) {
            // An exited process keeps naming its last cgroup until it is reaped.
            Ok(text) => {
                if super::unified_cgroup_path(&text).is_some_and(|path| path.starts_with(cgroup))
                    && !super::super::process::has_exited(pid)
                {
                    pids.push(pid);
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) => {}
            // `/proc` mounted with hidepid=1 hides other users' processes. Where
            // cgroup folders are visible, a missing one already shows that no
            // such process is in it: the kernel only removes an empty cgroup.
            Err(_) if cgroup_paths_visible() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(pids)
}

/// The processes in a cgroup and every cgroup below it, sorted. A cgroup whose
/// folder is missing lists the processes `/proc` still places in it. Any
/// listing or walk that cannot be read is an error: a scope that cannot be
/// listed is never taken for an empty one.
fn member_pids(cgroup: &Path) -> io::Result<Vec<u32>> {
    #[cfg(test)]
    if let Some(pids) = LISTING_FAULTS.with(|slot| slot.borrow().running_members.clone()) {
        return Ok(still_running(&pids));
    }
    #[cfg(test)]
    if let Some(listing) = LISTING_FAULTS.with(|slot| {
        let mut faults = slot.borrow_mut();
        match faults.listings.len() {
            0 => None,
            1 => faults.listings.front().cloned(),
            _ => faults.listings.pop_front(),
        }
    }) {
        return Ok(listing);
    }
    let gone = |directory: &Path, error: &io::Error| {
        error.kind() == io::ErrorKind::NotFound && matches!(directory.try_exists(), Ok(false))
    };
    let mut pids = Vec::new();
    let mut pending = vec![cgroup.to_path_buf()];
    while let Some(directory) = pending.pop() {
        match std::fs::read_to_string(directory.join("cgroup.procs")) {
            Ok(text) => pids.extend(
                text.split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok()),
            ),
            Err(error) if gone(&directory, &error) => {
                // A child cgroup removed while it was being listed has no
                // processes; the scope itself is looked up in `/proc`.
                if directory == cgroup {
                    pids.extend(processes_naming(cgroup)?);
                }
                continue;
            }
            Err(error) => return Err(error),
        }
        #[cfg(test)]
        if LISTING_FAULTS.with(|slot| slot.borrow().walk_error) {
            return Err(io::Error::other("injected cgroup walk failure"));
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if gone(&directory, &error) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// Open a pidfd for `pid`; ESRCH means that no such process is left. Older
/// kernels (6.8 does, 6.18 no longer) answer EINVAL instead for a process that
/// was reaped while its number still names the process group or session of
/// another one, as when a command's shell has exited and its child runs on.
/// EINVAL counts as gone only if signal 0 finds no such process either.
fn pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    use crate::process_identity::{probe_process, ProcessLiveness};
    raw_pidfd_open(pid).map_err(|error| {
        if error.raw_os_error() == Some(libc::EINVAL)
            && probe_process(pid).0 == ProcessLiveness::Gone
        {
            return io::Error::from_raw_os_error(libc::ESRCH);
        }
        error
    })
}

fn raw_pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    #[cfg(test)]
    if let Some(errno) = LISTING_FAULTS.with(|slot| slot.borrow().pidfd_errno) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    let pid = libc::pid_t::try_from(pid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))?;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        #[cfg(test)]
        if let (Some(libc::ESRCH), Some(errno)) = (
            error.raw_os_error(),
            LISTING_FAULTS.with(|slot| slot.borrow().gone_errno),
        ) {
            return Err(io::Error::from_raw_os_error(errno));
        }
        return Err(error);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn pidfd_send_signal(fd: &OwnedFd, signal: i32) -> io::Result<()> {
    #[cfg(test)]
    if let Some(errno) = LISTING_FAULTS.with(|slot| slot.borrow().signal_errno) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0_u32,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static PIDFDS_UNAVAILABLE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make this thread behave as if the kernel had no pidfds (before Linux 5.3).
#[cfg(test)]
pub(crate) fn with_pidfds_unavailable_for_test<T>(run: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            PIDFDS_UNAVAILABLE_FOR_TEST.with(|slot| slot.set(false));
        }
    }
    PIDFDS_UNAVAILABLE_FOR_TEST.with(|slot| slot.set(true));
    let _restore = Restore;
    run()
}

/// Whether AFT can open pidfds and signal through them. Kernels before 5.3
/// lack `pidfd_open` (ENOSYS), and a sandbox can refuse either call on any
/// kernel (EPERM or EACCES). AFT's own process, sent signal 0, shows both.
fn pidfds_usable() -> bool {
    #[cfg(test)]
    if PIDFDS_UNAVAILABLE_FOR_TEST.with(std::cell::Cell::get) {
        return false;
    }
    // Another failure (no descriptors left) can pass, so it is not remembered.
    let probe = || match pidfd_open(std::process::id()).and_then(|own| pidfd_send_signal(&own, 0)) {
        Ok(()) => Some(true),
        Err(error) => matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EPERM | libc::EACCES)
        )
        .then_some(false),
    };
    #[cfg(test)]
    if LISTING_FAULTS.with(|slot| {
        let faults = slot.borrow();
        faults.pidfd_errno.is_some() || faults.signal_errno.is_some()
    }) {
        return probe().unwrap_or(true);
    }
    static USABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(usable) = USABLE.get() {
        return *usable;
    }
    match probe() {
        Some(usable) => *USABLE.get_or_init(|| usable),
        None => true,
    }
}

/// Whether the process behind a pidfd has exited (zombies included).
fn pidfd_exited(fd: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    (unsafe { libc::poll(&mut poll, 1, 0) }) > 0
}

/// The most listings of a scope taken while waiting for two in a row to agree.
const MAX_LISTINGS: usize = 8;

/// Signal every process in `cgroup` that has not exited, and return the
/// pidfds of the ones still running; signal 0 only finds them. A listed pid
/// can exit and be given to an unrelated process before it is signalled, so
/// each is signalled through a pidfd, which names one process for good. A pid
/// still listed after its pidfd was opened belongs to that pidfd's process,
/// if that process is still alive when signalled; a dead one makes the signal
/// fail harmlessly. The scope is listed again until two listings agree, so a
/// process that appears meanwhile is opened and signalled too.
///
/// It fails closed: an unreadable listing, a pidfd that cannot be opened for
/// any reason but the process being gone (EMFILE included), or listings that
/// never settle are errors, never an empty scope.
fn signal_members(cgroup: &Path, signal: i32) -> io::Result<Vec<OwnedFd>> {
    signal_members_after(cgroup, signal, || {}, &mut false)
}

/// [`signal_members`], running `before` once, right before the first signal
/// actually sent; it does not run when nothing is sent. `sent` is set once a
/// process has accepted the signal, whether or not the listing then fails.
fn signal_members_after(
    cgroup: &Path,
    signal: i32,
    before: impl FnOnce(),
    sent: &mut bool,
) -> io::Result<Vec<OwnedFd>> {
    let mut before = Some(before);
    let mut opened = std::collections::BTreeMap::<u32, OwnedFd>::new();
    let mut signalled = std::collections::BTreeSet::<u32>::new();
    let mut previous = member_pids(cgroup)?;
    for _ in 0..MAX_LISTINGS {
        for &pid in &previous {
            if opened.contains_key(&pid) {
                continue;
            }
            match pidfd_open(pid) {
                Ok(fd) => {
                    opened.insert(pid, fd);
                }
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => return Err(error),
            }
        }
        let current = member_pids(cgroup)?;
        for pid in &current {
            let Some(fd) = opened.get(pid) else { continue };
            if signal != 0 && !pidfd_exited(fd) && signalled.insert(*pid) {
                // Signal 0 asks for permission without sending anything. A
                // process that refuses it is still returned as running.
                if pidfd_send_signal(fd, 0).is_err() {
                    continue;
                }
                if let Some(before) = before.take() {
                    before();
                }
                *sent |= pidfd_send_signal(fd, signal).is_ok();
            }
        }
        if current == previous {
            return Ok(opened
                .into_iter()
                .filter(|(pid, fd)| current.binary_search(pid).is_ok() && !pidfd_exited(fd))
                .map(|(_, fd)| fd)
                .collect());
        }
        previous = current;
    }
    Err(io::Error::other("task scope membership kept changing"))
}

/// SIGTERM every process in `cgroup`, then wait the termination grace period,
/// ending early once none is left running. `before` runs right before the
/// first SIGTERM actually sent, and not at all when none is. Returns false when
/// no process accepted the signal: pidfds are missing or refused, the scope
/// could not be listed, or it lists nothing. The caller then looks at the
/// process group instead.
pub(super) fn terminate_members(
    cgroup: &Path,
    before: impl FnOnce(),
    mut reap: impl FnMut(),
) -> bool {
    if !pidfds_usable() {
        return false;
    }
    let mut sent = false;
    // A listing that never settles may still hide members, so once a signal is
    // sent the full grace period runs unless a listing shows none left running.
    // The caller then writes `cgroup.kill` and checks that the scope is empty.
    let _ = signal_members_after(cgroup, libc::SIGTERM, before, &mut sent);
    if !sent {
        return false;
    }
    let started = Instant::now();
    while started.elapsed() < super::super::process::TERMINATE_GRACE {
        reap();
        if signal_members(cgroup, 0).is_ok_and(|live| live.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// SIGKILL every process in `cgroup` through pidfds, for a kernel without
/// `cgroup.kill` (before Linux 5.14) or a `cgroup.kill` write that failed.
/// Returns whether the scope was confirmed empty; false whenever that cannot
/// be shown. Without usable pidfds nothing is sent here: the process group is
/// killed instead, and only an empty listing confirms the scope.
pub(super) fn kill_members(cgroup: &Path) -> bool {
    if !pidfds_usable() {
        return !has_members(cgroup);
    }
    for _ in 0..3 {
        let Ok(signalled) = signal_members(cgroup, libc::SIGKILL) else {
            return false;
        };
        if signalled.is_empty() {
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while !signalled.iter().all(pidfd_exited) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    !has_members(cgroup)
}

/// Whether a process may still be running in `cgroup` or below it. A listing
/// that cannot be read counts as possibly running.
pub(super) fn has_members(cgroup: &Path) -> bool {
    if pidfds_usable() {
        return signal_members(cgroup, 0).map_or(true, |live| !live.is_empty());
    }
    member_pids(cgroup).map_or(true, |pids| !pids.is_empty())
}

fn open_kill_file(path: &Path) -> io::Result<File> {
    #[cfg(test)]
    if let Some(error) = OPEN_ERROR_FOR_TEST.with(|slot| slot.borrow_mut().take()) {
        return Err(error(path));
    }
    OpenOptions::new().write(true).open(path)
}

#[cfg(test)]
type OpenErrorForTest = Box<dyn FnOnce(&Path) -> io::Error>;

#[cfg(test)]
thread_local! {
    static OPEN_ERROR_FOR_TEST: std::cell::RefCell<Option<OpenErrorForTest>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_scope_kill_open_error_for_test<T>(
    error: impl FnOnce(&Path) -> io::Error + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<OpenErrorForTest>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OPEN_ERROR_FOR_TEST.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(OPEN_ERROR_FOR_TEST.with(|slot| slot.replace(Some(Box::new(error)))));
    run()
}

fn kill_with(cgroup: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let existed_before = cgroup.try_exists();
    let (phase, result) = match open_kill_file(&cgroup.join("cgroup.kill")) {
        Ok(mut file) => ("write", write(&mut file)),
        Err(error) => ("open", Err(error)),
    };
    let Err(error) = result else { return Ok(()) };
    let exists_after = cgroup.try_exists();
    // The process-group kill can empty the scope before we reach cgroup.kill.
    // Linux can return ENOENT or ENODEV from either open or write while
    // systemd removes the scope. Accept neither without proof it is gone: the
    // folder is missing and no process is still placed in the scope.
    if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENODEV))
        && matches!(exists_after, Ok(false))
        && processes_naming(cgroup).is_ok_and(|pids| pids.is_empty())
    {
        return Ok(());
    }
    log::warn!(
        "task scope kill {phase} failed for {}: {error} (errno={:?}, existed before={existed_before:?}, exists after={exists_after:?})",
        cgroup.display(),
        error.raw_os_error(),
    );
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn task_scope_kill_accepts_collection_between_open_and_write() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().join("scope");
        for errno in [libc::ENODEV, libc::ENOENT] {
            fs::create_dir(&scope).unwrap();
            fs::write(scope.join("cgroup.kill"), "0").unwrap();
            kill_with(&scope, |_| {
                fs::remove_dir_all(&scope).unwrap();
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap();
        }
    }

    #[test]
    fn task_scope_kill_requires_directory_absence_for_collection() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("cgroup.kill"), "0").unwrap();
        for errno in [libc::ENODEV, libc::ENOENT] {
            let error = with_scope_kill_open_error_for_test(
                move |_| io::Error::from_raw_os_error(errno),
                || kill(root.path()).unwrap_err(),
            );
            assert_eq!(error.raw_os_error(), Some(errno));
            let error =
                kill_with(root.path(), |_| Err(io::Error::from_raw_os_error(errno))).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn task_scope_kill_preserves_other_write_errors_even_if_scope_disappears() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().join("scope");
        fs::create_dir(&scope).unwrap();
        fs::write(scope.join("cgroup.kill"), "0").unwrap();
        let error = kill_with(&scope, |_| {
            fs::remove_dir_all(&scope).unwrap();
            Err(io::Error::from_raw_os_error(libc::EACCES))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}

#[cfg(test)]
mod membership_tests {
    use super::*;

    fn sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    }

    /// `/proc` names the cgroup of every process, whether or not the cgroup's
    /// folder is visible, and finds the processes of cgroups below it too.
    #[test]
    fn task_scope_processes_are_found_through_proc() {
        let own = super::super::current_cgroup(std::process::id())
            .expect("requires a visible unified cgroup hierarchy");
        let mut child = sleeper();
        let found = processes_naming(&own).unwrap();
        let above = processes_naming(own.parent().unwrap()).unwrap();
        let elsewhere = processes_naming(&own.join("aft-no-such.scope")).unwrap();
        child.kill().unwrap();
        // Exited but not reaped: the zombie still names its cgroup.
        std::thread::sleep(Duration::from_millis(200));
        let after_exit = processes_naming(&own).unwrap();
        child.wait().unwrap();
        assert!(found.contains(&child.id()), "{found:?}");
        assert!(above.contains(&child.id()), "{above:?}");
        assert!(elsewhere.is_empty(), "{elsewhere:?}");
        assert!(!after_exit.contains(&child.id()), "{after_exit:?}");
    }

    /// EINVAL from `pidfd_open` means that a process is gone only when it is:
    /// for one that still runs it stays an error, so the scope is not taken for
    /// empty.
    #[test]
    fn task_scope_invalid_pidfd_answer_counts_as_gone_only_for_a_dead_process() {
        let mut child = sleeper();
        let pid = child.id();
        let refused = ListingFaults {
            pidfd_errno: Some(libc::EINVAL),
            ..Default::default()
        };
        let running = with_listing_faults_for_test(refused, || pidfd_open(pid).unwrap_err());
        child.kill().unwrap();
        child.wait().unwrap();
        let old_kernel = ListingFaults {
            gone_errno: Some(libc::EINVAL),
            ..Default::default()
        };
        let reaped = with_listing_faults_for_test(old_kernel, || pidfd_open(pid).unwrap_err());
        assert_eq!(running.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(reaped.raw_os_error(), Some(libc::ESRCH));
    }

    /// A process that refuses the signal keeps running: nothing is committed,
    /// the caller is told that nothing was sent, and the scope is not reported
    /// empty.
    #[test]
    fn task_scope_refused_signals_are_not_counted_as_sent() {
        let dir = tempfile::tempdir().unwrap();
        let mut member = sleeper();
        for (open, signal) in [
            (Some(libc::EPERM), None),
            (Some(libc::ENOSYS), None),
            (None, Some(libc::EPERM)),
        ] {
            let faults = ListingFaults {
                pidfd_errno: open,
                signal_errno: signal,
                running_members: Some(vec![member.id()]),
                ..Default::default()
            };
            let mut committed = false;
            let (sent, emptied) = with_listing_faults_for_test(faults, || {
                (
                    terminate_members(dir.path(), || committed = true, || {}),
                    kill_members(dir.path()),
                )
            });
            assert!(!sent, "open={open:?} signal={signal:?}");
            assert!(!committed, "open={open:?} signal={signal:?}");
            assert!(!emptied, "open={open:?} signal={signal:?}");
        }
        assert!(member.try_wait().unwrap().is_none());
        member.kill().unwrap();
        member.wait().unwrap();
    }

    /// A process that joins the scope between two listings is opened and
    /// signalled too: the scope is listed again until two listings agree.
    #[test]
    fn task_scope_term_reaches_a_member_that_appears_between_listings() {
        let dir = tempfile::tempdir().unwrap();
        let (mut first, mut late) = (sleeper(), sleeper());
        let faults = ListingFaults {
            listings: [
                vec![first.id()],
                vec![first.id(), late.id()],
                vec![first.id(), late.id()],
            ]
            .into(),
            ..Default::default()
        };
        with_listing_faults_for_test(faults, || {
            let _ = signal_members(dir.path(), libc::SIGTERM).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stopped = (false, false);
        while Instant::now() < deadline && !(stopped.0 && stopped.1) {
            stopped.0 |= first.try_wait().unwrap().is_some();
            stopped.1 |= late.try_wait().unwrap().is_some();
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = (first.kill(), late.kill(), first.wait(), late.wait());
        assert_eq!(stopped, (true, true), "a member was left unsignalled");
    }
}

#[cfg(test)]
mod grace_tests {
    use super::*;

    /// The kill commits to its outcome right before the first SIGTERM it
    /// actually sends. A listing that fails sends nothing, so nothing is
    /// committed; a listed process is signalled and commits once.
    #[test]
    fn task_scope_term_commits_only_when_a_signal_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let commits = std::cell::Cell::new(0);
        let failed = ListingFaults {
            pidfd_errno: Some(libc::EMFILE),
            listings: [vec![pid]].into(),
            ..Default::default()
        };
        with_listing_faults_for_test(failed, || {
            terminate_members(dir.path(), || commits.set(commits.get() + 1), || {})
        });
        let after_failure = commits.get();
        let listed = ListingFaults {
            listings: [vec![pid]].into(),
            ..Default::default()
        };
        with_listing_faults_for_test(listed, || {
            terminate_members(dir.path(), || commits.set(commits.get() + 1), || {})
        });
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        assert_eq!(after_failure, 0, "a failed listing committed the kill");
        assert_eq!(commits.get(), 1, "the SIGTERM sent did not commit once");
    }

    /// After SIGTERM, listings that never settle may hide members, so the
    /// full grace period runs before the caller's `cgroup.kill`.
    #[test]
    fn task_scope_term_keeps_its_grace_when_listings_never_settle() {
        let dir = tempfile::tempdir().unwrap();
        let mut sleepers: Vec<_> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let (a, b) = (sleepers[0].id(), sleepers[1].id());
        let faults = ListingFaults {
            listings: (0..4_000)
                .map(|round| if round % 2 == 0 { vec![a] } else { vec![b] })
                .collect(),
            ..Default::default()
        };
        let started = Instant::now();
        with_listing_faults_for_test(faults, || terminate_members(dir.path(), || {}, || {}));
        let elapsed = started.elapsed();
        for sleeper in &mut sleepers {
            let _ = sleeper.kill();
            let _ = sleeper.wait();
        }
        assert!(
            elapsed >= super::super::super::process::TERMINATE_GRACE,
            "the grace period was cut short: {elapsed:?}"
        );
    }
}

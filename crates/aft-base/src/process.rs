pub use aft_base::process_identity::ProcessIdentity;
/// Shared process-termination helpers for both foreground bash and background
/// bash tasks. Extracted to avoid duplication between `commands/bash.rs` and
/// `bash_background/registry.rs`.
///
/// Termination is graceful-first: SIGTERM + 2-second grace period, then
/// SIGKILL on Unix. On Windows, `taskkill /T /F` kills the entire process tree.
use std::process::Child;
#[cfg(windows)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::thread;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);
pub const LIVE_DESCENDANT_CAP: usize = 16;

/// Longest executable name kept for one process-group member, in characters.
/// The kernel's own limit is shorter (15 on Linux, 32 on macOS); this guards
/// the fallback paths.
pub const LIVE_DESCENDANT_NAME_CAP: usize = 64;

/// Appended to a member's shown command when it had arguments AFT left out.
pub const OMITTED_ARGUMENTS_MARKER: &str = "…";

pub use aft_base::protocol::{LiveDescendant, LiveDescendantsUnavailable};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod by_name;
#[cfg(target_os = "macos")]
pub mod macos_ancestry;

/// What a stop could verify about the processes it tried to end. The name dates
/// from when only time limits checked; every stop on macOS records it now.
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct TimeoutCleanup {
    pub incomplete: bool,
    pub observed_survivors: usize,
}

impl TimeoutCleanup {
    pub fn is_unconfirmed(&self) -> bool {
        self.incomplete || self.observed_survivors != 0
    }
}

/// One check of a task's process group.
#[derive(Debug, Clone)]
pub struct GroupListing {
    /// The live members found, at most [`LIVE_DESCENDANT_CAP`], lowest pid first.
    pub members: Vec<LiveDescendant>,
    /// Live members found beyond the cap.
    pub omitted: usize,
    /// The group may have members the listing could not see or read, so
    /// `members` may be only part of it.
    pub incomplete: bool,
    /// How many members belong to AFT's sandbox launcher and are therefore not in
    /// `members`. They still run, so a group that has one hasn't ended. Always 0 unless
    /// the listing came from [`live_command_members`].
    pub launchers: usize,
    /// The identities of every member found, not only the ones in `members`, and
    /// also of the sandbox launcher's own processes, which `members` leaves out,
    /// up to [`GROUP_IDENTITY_CAP`]. A later kill uses them to recognise the
    /// group as the task's while any member found here still runs.
    pub identities: Vec<ProcessIdentity>,
    /// More members were found than [`GROUP_IDENTITY_CAP`] identities kept.
    pub identities_truncated: bool,
}

/// The most member identities one check keeps. Far above the members a task
/// shows, so the display limit never limits which survivors a kill can stop,
/// while a task record stays bounded.
pub const GROUP_IDENTITY_CAP: usize = 1_024;

/// The identities of up to [`GROUP_IDENTITY_CAP`] of `pids`, in order, and
/// whether some were left out. Only that many start times are read.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn capped_identities(
    pids: impl ExactSizeIterator<Item = u32>,
    mut identity: impl FnMut(u32) -> Option<ProcessIdentity>,
) -> (Vec<ProcessIdentity>, bool) {
    let truncated = pids.len() > GROUP_IDENTITY_CAP;
    let identities = pids
        .take(GROUP_IDENTITY_CAP)
        .filter_map(&mut identity)
        .collect();
    (identities, truncated)
}

impl GroupListing {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn clean() -> Self {
        Self {
            members: Vec::new(),
            omitted: 0,
            incomplete: false,
            launchers: 0,
            identities: Vec::new(),
            identities_truncated: false,
        }
    }

    /// The group has no live member and the listing saw every process.
    pub fn is_clean(&self) -> bool {
        self.launchers == 0 && self.shows_no_survivor()
    }

    /// The command left nothing behind that its reader should hear of. Decide with
    /// [`Self::is_clean`] whether a kill or a cleanup is done: the launcher's processes
    /// have to end for that, too.
    pub fn shows_no_survivor(&self) -> bool {
        self.members.is_empty() && self.omitted == 0 && !self.incomplete
    }
}

/// Enumerate surviving members of a task's process group, at most
/// [`LIVE_DESCENDANT_CAP`] of them plus the count left out. A clean listing
/// means the group was checked and has no live member; an incomplete one keeps
/// the members it found; an error says why the group could not be checked.
pub fn live_process_group_members(pgid: i32) -> Result<GroupListing, LiveDescendantsUnavailable> {
    list_process_group(pgid, true, false)
}

/// The same for a command whose sandbox launcher makes its connections. A part of the
/// launcher then stays in the group until the last program that has them has ended. It
/// isn't something that the command left behind, so `members` leaves it out.
pub fn live_command_members(pgid: i32) -> Result<GroupListing, LiveDescendantsUnavailable> {
    list_process_group(pgid, true, true)
}

/// The identities of a process group's live members, without describing
/// them: no command lines and no account lookups, which can stall on a slow
/// directory service. Used where only proof of membership is needed.
pub fn process_group_identities(
    pgid: i32,
) -> Result<Vec<ProcessIdentity>, LiveDescendantsUnavailable> {
    list_process_group(pgid, false, false).map(|listing| listing.identities)
}

/// Verify that a group has no live members without collecting process descriptions.
pub fn process_group_is_clean(pgid: i32) -> bool {
    list_process_group(pgid, false, false).is_ok_and(|listing| listing.is_clean())
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(unused_variables)
)]
fn list_process_group(
    pgid: i32,
    describe: bool,
    without_launcher: bool,
) -> Result<GroupListing, LiveDescendantsUnavailable> {
    #[cfg(any(test, feature = "test-support"))]
    test_hooks::observe_listing();
    #[cfg(any(test, all(unix, feature = "test-support")))]
    if group_listing_test::listing_fails(pgid) {
        return Err(LiveDescendantsUnavailable::ListingFailed);
    }
    #[cfg(target_os = "linux")]
    return linux_process_group_members(pgid, describe, without_launcher);
    #[cfg(target_os = "macos")]
    {
        // Only Linux starts commands behind a launcher that a listing can skip.
        let _ = without_launcher;
        macos_process_group_members(pgid, describe)
    }
    #[cfg(windows)]
    {
        let _ = pgid;
        return Err(LiveDescendantsUnavailable::UnsupportedPlatform);
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = pgid;
        return Err(LiveDescendantsUnavailable::UnsupportedPlatform);
    }
}

/// Fault injection for tests, keyed by process group so parallel tests do not
/// collide.
#[cfg(any(test, all(unix, feature = "test-support")))]
pub mod group_listing_test {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static LISTING_FAILS: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn fail_listing(pgid: i32) {
        LISTING_FAILS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(pgid);
    }

    #[cfg(any(all(target_os = "linux", test), all(unix, feature = "test-support")))]
    pub fn scoped_listing_failure(pgid: i32) -> impl Drop {
        struct RestoreListing(i32);

        impl Drop for RestoreListing {
            fn drop(&mut self) {
                LISTING_FAILS.get().unwrap().lock().unwrap().remove(&self.0);
            }
        }

        fail_listing(pgid);
        RestoreListing(pgid)
    }

    pub(super) fn listing_fails(pgid: i32) -> bool {
        LISTING_FAILS
            .get()
            .is_some_and(|groups| groups.lock().unwrap().contains(&pgid))
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(unix), allow(dead_code))]
#[doc(hidden)]
pub mod test_hooks {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static SIGKILL_DENIED: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    static MEMBERS_INVISIBLE: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    static MEMBERS_UNREADABLE: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    static OUTSIDERS_UNREADABLE: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    #[cfg(target_os = "linux")]
    thread_local! { static SIGNAL_EVENTS: std::cell::RefCell<Option<(i32, std::sync::Arc<Mutex<Vec<&'static str>>>)>> = const { std::cell::RefCell::new(None) }; }
    thread_local! { static LISTING_OBSERVER: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) }; }
    #[cfg(target_os = "linux")]
    thread_local! { static WALK_PAUSE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) }; }

    /// Run `pause` once, inside the first walk of `/proc` on this thread
    /// while `run` runs: after the walk has listed the process ids and before
    /// it reads any of them. A test uses it to change the group exactly
    /// between the two steps.
    #[cfg(target_os = "linux")]
    pub fn with_walk_pause<T>(pause: impl FnOnce() + 'static, run: impl FnOnce() -> T) -> T {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                WALK_PAUSE.with(|slot| slot.take());
            }
        }
        WALK_PAUSE.with(|slot| slot.replace(Some(Box::new(pause))));
        let _restore = Restore;
        run()
    }

    #[cfg(target_os = "linux")]
    pub fn walk_enumerated() {
        let pause = WALK_PAUSE.with(|slot| slot.borrow_mut().take());
        if let Some(pause) = pause {
            pause();
        }
    }

    /// Run `observe` at every process-group listing on this thread.
    pub fn with_listing_observer<T>(observe: impl Fn() + 'static, run: impl FnOnce() -> T) -> T {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                LISTING_OBSERVER.with(|slot| slot.take());
            }
        }
        LISTING_OBSERVER.with(|slot| slot.replace(Some(Box::new(observe))));
        let _restore = Restore;
        run()
    }

    pub(super) fn observe_listing() {
        LISTING_OBSERVER.with(|slot| {
            if let Some(observe) = slot.borrow().as_ref() {
                observe();
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub fn with_signal_events<T>(
        pgid: i32,
        events: std::sync::Arc<Mutex<Vec<&'static str>>>,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                SIGNAL_EVENTS.with(|slot| slot.take());
            }
        }
        SIGNAL_EVENTS.with(|slot| slot.replace(Some((pgid, events))));
        let _restore = Restore;
        run()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn signal_event(pgid: i32, event: &'static str) {
        SIGNAL_EVENTS.with(|slot| {
            if let Some((group, events)) = slot.borrow().as_ref() {
                if *group == pgid {
                    events.lock().unwrap().push(event);
                }
            }
        });
    }

    fn insert(set: &OnceLock<Mutex<HashSet<i32>>>, pgid: i32) {
        set.get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(pgid);
    }

    fn contains(set: &OnceLock<Mutex<HashSet<i32>>>, pgid: i32) -> bool {
        set.get()
            .is_some_and(|groups| groups.lock().unwrap().contains(&pgid))
    }

    /// Leave this group's members out of the process listing while they stay
    /// alive, as `/proc` mounted with `hidepid=2` does for another user's
    /// processes.
    #[doc(hidden)]
    pub fn hide_members(pgid: i32) {
        insert(&MEMBERS_INVISIBLE, pgid);
    }

    pub(super) fn members_invisible(pgid: i32) -> bool {
        contains(&MEMBERS_INVISIBLE, pgid)
    }

    /// Make this group's members' `/proc/<pid>/stat` unreadable, as `/proc`
    /// mounted with `hidepid=1` does for another user's processes.
    #[doc(hidden)]
    pub fn make_members_unreadable(pgid: i32) {
        insert(&MEMBERS_UNREADABLE, pgid);
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn members_unreadable(pgid: i32) -> bool {
        contains(&MEMBERS_UNREADABLE, pgid)
    }

    /// While listing this group, make every process outside it unreadable, as
    /// `/proc` mounted with `hidepid=1` does for other users' processes. The
    /// group's own members stay readable.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[doc(hidden)]
    pub fn make_outsiders_unreadable(pgid: i32) {
        insert(&OUTSIDERS_UNREADABLE, pgid);
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn outsiders_unreadable(pgid: i32) -> bool {
        contains(&OUTSIDERS_UNREADABLE, pgid)
    }

    /// Make every listing of this group fail, as an unreadable `/proc` would.
    #[cfg(unix)]
    #[doc(hidden)]
    pub fn fail_listing(pgid: i32) {
        super::group_listing_test::fail_listing(pgid);
    }

    /// Make the group SIGKILL reach no member of this group, as it does for
    /// members owned by another user (the kernel answers EPERM for them).
    /// Members that ignore SIGTERM then survive the kill.
    #[doc(hidden)]
    pub fn deny_sigkill(pgid: i32) {
        SIGKILL_DENIED
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(pgid);
    }

    #[cfg(unix)]
    pub(super) fn sigkill_denied(pgid: i32) -> bool {
        SIGKILL_DENIED
            .get()
            .is_some_and(|groups| groups.lock().unwrap().contains(&pgid))
    }
}

/// Cut a name to [`LIVE_DESCENDANT_NAME_CAP`] characters and mask anything in
/// it that looks like a credential.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn safe_name(name: &str) -> String {
    let name = name.trim();
    let name = if name.chars().count() <= LIVE_DESCENDANT_NAME_CAP {
        name.to_string()
    } else {
        let mut cut = name
            .chars()
            .take(LIVE_DESCENDANT_NAME_CAP - 1)
            .collect::<String>();
        cut.push('…');
        cut
    };
    aft_base::log_redact::aft_redactor(&name).into_owned()
}

/// The command shown for a group member: its executable name, plus
/// [`OMITTED_ARGUMENTS_MARKER`] when it had arguments. See
/// [`LiveDescendant::command`] for why the arguments are left out.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shown_command(name: &str, has_arguments: bool) -> Option<String> {
    let name = safe_name(name);
    if name.is_empty() {
        return None;
    }
    Some(if has_arguments {
        format!("{name} {OMITTED_ARGUMENTS_MARKER}")
    } else {
        name
    })
}

/// Whether a process may have had arguments beyond its program name. An empty
/// argument list means they could not be read (macOS hides another user's), so
/// it counts as "may have".
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arguments_may_be_present(args: &[String]) -> bool {
    args.len() != 1
}

/// The first word of a process's first argument, or its command name when that
/// argument cannot be read. A process can rewrite its
/// arguments into one title string (`setproctitle`), so everything after the
/// first whitespace may be argument text and is dropped.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn safe_argv0(first_argument: Option<&String>, comm: &str) -> String {
    let word = first_argument
        .and_then(|argument| argument.split_whitespace().next())
        .unwrap_or(comm);
    safe_name(word)
}

/// The account name for a user ID, or the ID itself when it has no name.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_name(uid: u32) -> String {
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0 as libc::c_char; 4096];
    // SAFETY: entry, buffer and result outlive the call, and the buffer
    // length passed is the buffer's real length.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if status == 0 && !result.is_null() && !entry.pw_name.is_null() {
        // SAFETY: a successful lookup points pw_name at a NUL-terminated
        // string inside `buffer`, which is still alive.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }.to_string_lossy();
        if !name.is_empty() {
            return name.into_owned();
        }
    }
    uid.to_string()
}

/// Describe at most [`LIVE_DESCENDANT_CAP`] group members, lowest pid first,
/// and count the rest without describing them. Listing a member is cheap (its
/// pid and group); describing it reads its command line and owner, so that work
/// stops at the cap however large the group is.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bounded_members<C>(
    mut candidates: Vec<(u32, C)>,
    mut describe: impl FnMut(u32, C) -> Option<LiveDescendant>,
) -> (Vec<LiveDescendant>, usize) {
    candidates.sort_by_key(|(pid, _)| *pid);
    let mut rest = candidates.into_iter();
    let members = rest
        .by_ref()
        .filter_map(|(pid, candidate)| describe(pid, candidate))
        .take(LIVE_DESCENDANT_CAP)
        .collect();
    (members, rest.count())
}

/// What one walk of the process table found for a group.
#[cfg(any(target_os = "linux", target_os = "macos"))]
enum GroupWalk {
    /// Signal 0 to the group failed with ESRCH: no process is left in it,
    /// zombies included. The kernel answers that at a single instant, so it
    /// needs no second look.
    Gone,
    /// The members the walk found.
    Listed(GroupListing),
}

/// Turn walks of the process table into one listing, walking a second time
/// when the first found no live member.
///
/// A walk lists the process ids first and reads each process afterwards, so
/// it is not one snapshot. A member can fork a child after the ids were
/// listed and exit before its own entry is read: the walk then sees only an
/// exited process while the child runs. A clean walk is therefore not proof
/// on its own. A process the first walk missed was already running when the
/// second walk listed its ids, so the second walk sees it unless it, too,
/// forks and exits before its entry is read. The listing is clean only when
/// two consecutive walks agree that no member is alive, or the kernel says
/// the group is gone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn confirmed_group_listing(
    mut walk: impl FnMut() -> Result<GroupWalk, LiveDescendantsUnavailable>,
) -> Result<GroupListing, LiveDescendantsUnavailable> {
    match walk()? {
        GroupWalk::Gone => return Ok(GroupListing::clean()),
        GroupWalk::Listed(listing) if !listing.is_clean() => return Ok(listing),
        GroupWalk::Listed(_) => {}
    }
    Ok(match walk()? {
        GroupWalk::Gone => GroupListing::clean(),
        GroupWalk::Listed(listing) => listing,
    })
}

#[cfg(target_os = "linux")]
fn linux_process_group_members(
    pgid: i32,
    describe: bool,
    without_launcher: bool,
) -> Result<GroupListing, LiveDescendantsUnavailable> {
    confirmed_group_listing(|| linux_group_walk(pgid, describe, without_launcher))
}

#[cfg(target_os = "linux")]
fn linux_group_walk(
    pgid: i32,
    describe: bool,
    without_launcher: bool,
) -> Result<GroupWalk, LiveDescendantsUnavailable> {
    // An empty group needs no /proc walk. EPERM still means the group exists
    // and must be enumerated, including reparented descendants.
    if pgid > 0 && process_group_gone(pgid) {
        return Ok(GroupWalk::Gone);
    }
    #[cfg(test)]
    PROC_SCAN_COUNT.with(|count| count.set(count.get() + 1));
    // A group that exists but cannot be listed is not an empty group.
    let entries =
        std::fs::read_dir("/proc").map_err(|_| LiveDescendantsUnavailable::ListingFailed)?;
    let pids = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .collect::<Vec<_>>();
    #[cfg(test)]
    test_hooks::walk_enumerated();
    let mut candidates = Vec::new();
    let mut launchers = Vec::new();
    let mut zombies = 0_usize;
    let mut unreadable = 0_usize;
    for pid in pids {
        match linux_proc_entry(pid, pgid) {
            ProcEntry::Member(_) if without_launcher && linux_is_sandbox_launcher(pid) => {
                launchers.push(pid)
            }
            ProcEntry::Member(comm) => candidates.push((pid, comm)),
            ProcEntry::Zombie => zombies += 1,
            ProcEntry::Unreadable => unreadable += 1,
            ProcEntry::Elsewhere => {}
        }
    }
    // An unreadable entry may be a member of this group. With none of them,
    // a group the probe found alive must show at least one member or zombie.
    let incomplete =
        unreadable > 0 || (candidates.is_empty() && launchers.is_empty() && zombies == 0);
    let mut walk = group_listing(pgid, candidates, incomplete, describe, |pid, comm| {
        Some(linux_describe_member(pid, comm))
    });
    if let GroupWalk::Listed(listing) = &mut walk {
        // They prove the group as well as the command's own processes do.
        listing.launchers = launchers.len();
        let room = GROUP_IDENTITY_CAP.saturating_sub(listing.identities.len());
        let launchers = launchers.into_iter().take(room);
        listing
            .identities
            .extend(launchers.filter_map(ProcessIdentity::of));
    }
    Ok(walk)
}

/// How many system call filters the kernel holds for a process, since Linux 5.9.
#[cfg(target_os = "linux")]
fn linux_filter_count(process: &str) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{process}/status")).ok()?;
    let count = status
        .lines()
        .find_map(|line| line.strip_prefix("Seccomp_filters:"))?;
    count.trim().parse().ok()
}

#[cfg(target_os = "linux")]
static OWN_FILTER_COUNT: std::sync::LazyLock<Option<u32>> =
    std::sync::LazyLock::new(|| linux_filter_count("self"));

/// Read once how many system call filters AFT itself has, before it starts a command.
pub fn remember_own_filter_count() {
    #[cfg(target_os = "linux")]
    std::sync::LazyLock::force(&OWN_FILTER_COUNT);
}

/// Whether a process of a command that runs without bubblewrap belongs to AFT's sandbox
/// launcher. The launcher gives filters only to the command, and a process never loses
/// one, so a process with as few as AFT itself isn't the command's, whatever it says of
/// itself. Without a number to compare, it counts as the command's.
#[cfg(target_os = "linux")]
fn linux_is_sandbox_launcher(pid: u32) -> bool {
    OWN_FILTER_COUNT.is_some_and(|own| linux_filter_count(&pid.to_string()) == Some(own))
}

/// Build a listing from the members found. An incomplete listing of a group
/// that has exited since the walk is gone; otherwise it keeps the members it
/// did find and stays marked incomplete, so it never reads as a clean kill.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn group_listing<C>(
    pgid: i32,
    candidates: Vec<(u32, C)>,
    incomplete: bool,
    describe_members: bool,
    describe: impl FnMut(u32, C) -> Option<LiveDescendant>,
) -> GroupWalk {
    if incomplete && process_group_gone(pgid) {
        return GroupWalk::Gone;
    }
    let mut candidates = candidates;
    candidates.sort_by_key(|(pid, _)| *pid);
    let (identities, identities_truncated) =
        capped_identities(candidates.iter().map(|(pid, _)| *pid), ProcessIdentity::of);
    let (members, omitted) = if describe_members {
        bounded_members(candidates, describe)
    } else {
        (Vec::new(), candidates.len())
    };
    GroupWalk::Listed(GroupListing {
        members,
        omitted,
        incomplete,
        launchers: 0,
        identities,
        identities_truncated,
    })
}

/// Whether the group has no process left, zombies included. Signal 0 that
/// succeeds, or fails with EPERM (a member AFT may not signal), means it
/// still exists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn process_group_gone(pgid: i32) -> bool {
    (unsafe { libc::kill(-pgid, 0) } == -1)
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Both the saved birth and current group membership must still match.
pub fn is_running_in_group(identity: &ProcessIdentity, pgid: i32) -> bool {
    let matches = if identity.native_birth.is_some() {
        ProcessIdentity::of(identity.pid).is_some_and(|current| identity.same_process(&current))
    } else {
        aft_base::process_identity::process_start_time_ms(identity.pid)
            == Some(identity.started_at_ms)
    };
    matches && process_group_of(identity.pid) == Some(pgid)
}

/// Whether `pid` has exited, a zombie waiting to be reaped included. Unknown
/// on other platforms, where it reports false.
#[cfg(unix)]
pub fn has_exited(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    return std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            parse_proc_stat(&stat).map(|(_, state, _)| matches!(state, "Z" | "X" | "x"))
        })
        .unwrap_or(true);
    #[cfg(target_os = "macos")]
    return macos_kinfo(pid).is_none_or(|info| info.has_exited());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        false
    }
}

/// The process group a process belongs to, read the same way for every user's
/// processes. `None` when it has exited or the platform has no such reading.
fn process_group_of(pid: u32) -> Option<i32> {
    #[cfg(target_os = "linux")]
    return std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| parse_proc_stat(&stat).map(|(_, _, pgrp)| pgrp));
    #[cfg(target_os = "macos")]
    return macos_kinfo(pid).map(|info| info.pgid);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}
#[cfg(all(test, target_os = "linux"))]
thread_local! { static PROC_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// What one `/proc/<pid>` entry says about a process group.
#[cfg(target_os = "linux")]
enum ProcEntry {
    /// A live member, with its command name.
    Member(String),
    /// A member that has exited but is not yet reaped.
    Zombie,
    /// In another group, or gone since the directory was listed.
    Elsewhere,
    /// Its `stat` could not be read, so it may or may not be a member.
    Unreadable,
}

#[cfg(target_os = "linux")]
fn linux_proc_entry(pid: u32, expected_pgid: i32) -> ProcEntry {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        // The process exited after its directory was listed.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return ProcEntry::Elsewhere;
        }
        Err(_) => return ProcEntry::Unreadable,
    };
    let Some((comm, state, pgrp)) = parse_proc_stat(&stat) else {
        return ProcEntry::Unreadable;
    };
    if pgrp != expected_pgid {
        #[cfg(any(test, feature = "test-support"))]
        if test_hooks::outsiders_unreadable(expected_pgid) {
            return ProcEntry::Unreadable;
        }
        return ProcEntry::Elsewhere;
    }
    #[cfg(any(test, feature = "test-support"))]
    if test_hooks::members_invisible(pgrp) {
        return ProcEntry::Elsewhere;
    }
    #[cfg(any(test, feature = "test-support"))]
    if test_hooks::members_unreadable(pgrp) {
        return ProcEntry::Unreadable;
    }
    if state == "Z" {
        ProcEntry::Zombie
    } else {
        ProcEntry::Member(comm)
    }
}

/// Whether `pid` has exited while its parent has not reaped it: the kernel
/// reports it as a zombie, and `kill(pid, 0)` still succeeds for it.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
#[doc(hidden)]
pub fn child_is_zombie_for_test(pid: u32) -> bool {
    let zombie = macos_kinfo(pid).is_some_and(|info| info.state == SZOMB);
    zombie && unsafe { libc::kill(pid as i32, 0) } == 0
}

/// A child that has exited and waits to be reaped, as a zombie. Returns the
/// unreaped child so a caller can read its record from the kernel. Do not call
/// `wait` on it before that check, and drop it afterwards to reap it. A
/// short-lived `/usr/bin/true` is used because a shell can stay visible as
/// running for a moment after its exit.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
#[doc(hidden)]
pub fn spawn_unreaped_zombie_for_test() -> Child {
    let child = std::process::Command::new("/usr/bin/true")
        .spawn()
        .expect("spawn zombie stand-in");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !child_is_zombie_for_test(child.id()) {
        assert!(
            Instant::now() < deadline,
            "the child did not become a zombie"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

/// The command name, state and process group from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn parse_proc_stat(stat: &str) -> Option<(String, &str, i32)> {
    let (comm, state, _, pgrp) = proc_relationships(stat)?;
    Some((comm.to_owned(), state, pgrp))
}

#[cfg(target_os = "linux")]
fn proc_relationships(stat: &str) -> Option<(&str, &str, u32, i32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(") ")?;
    let comm = stat.get(open + 1..close)?;
    let mut fields = stat.get(close + 2..)?.split_whitespace();
    let state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    Some((comm, state, ppid, pgrp))
}

#[cfg(target_os = "linux")]
fn linux_describe_member(pid: u32, comm: String) -> LiveDescendant {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut args = cmdline
        .split(|byte| *byte == 0)
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect::<Vec<_>>();
    // The command line ends with a NUL, which leaves one empty piece.
    if args.last().is_some_and(String::is_empty) {
        args.pop();
    }
    let argv0 = safe_argv0(args.first().filter(|value| !value.is_empty()), &comm);
    // /proc/<pid>/status is normally readable for every user's processes; its
    // Uid line lists the real, effective, saved and filesystem IDs. When it
    // cannot be read the owner is left unknown.
    let user = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))?
                .split_whitespace()
                .next()?
                .parse::<u32>()
                .ok()
        })
        .map(user_name);
    LiveDescendant {
        pid,
        command: shown_command(&comm, arguments_may_be_present(&args)),
        comm: safe_name(&comm),
        argv0,
        user,
    }
}

#[cfg(target_os = "macos")]
fn macos_process_group_members(
    pgid: i32,
    describe: bool,
) -> Result<GroupListing, LiveDescendantsUnavailable> {
    confirmed_group_listing(|| macos_group_walk(pgid, describe))
}

/// One walk of the group: `proc_listpgrppids` lists its process ids at one
/// instant, and each process is read afterwards, so a process forked between
/// the two is missed as on Linux.
#[cfg(target_os = "macos")]
fn macos_group_walk(pgid: i32, describe: bool) -> Result<GroupWalk, LiveDescendantsUnavailable> {
    use std::ffi::{c_char, c_int, c_void};

    #[link(name = "proc")]
    extern "C" {
        fn proc_listpgrppids(pgrpid: u32, buffer: *mut c_void, buffersize: c_int) -> c_int;
        fn proc_name(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }

    if pgid <= 0 {
        // Not a process group number: there is no group to list.
        return Ok(GroupWalk::Gone);
    }
    let mut pids = vec![0_u32; 16_384];
    let count = unsafe {
        proc_listpgrppids(
            pgid as u32,
            pids.as_mut_ptr().cast(),
            i32::try_from(pids.len() * std::mem::size_of::<u32>()).unwrap_or(i32::MAX),
        )
    };
    if count < 0 {
        return Err(LiveDescendantsUnavailable::ListingFailed);
    }
    pids.truncate(count as usize);
    #[cfg(any(test, feature = "test-support"))]
    if test_hooks::members_invisible(pgid) {
        pids.clear();
    }
    // kern.proc.pid answers for every user's processes. proc_name does not:
    // it fails with EPERM for another user's process, and dropping the member
    // on that failure hid exactly the processes a kill cannot reach. Only a
    // process that is gone, a zombie, or in another group is left out.
    //
    //
    // A process that has exited but is not reaped yet keeps its pid, its group
    // and a working signal 0, and `kern.proc.pid` still answers for it. Only
    // its own record says it is gone, so that record decides.
    let mut exited = 0_usize;
    let mut candidates = Vec::new();
    for pid in pids.into_iter().filter(|pid| *pid != 0) {
        let Some(info) = macos_kinfo(pid) else {
            // Signal 0 that fails with ESRCH is the only proof it is gone; any
            // other answer leaves a process that may still run, so it stays in
            // the listing for the group check to settle.
            if macos_pid_exists(pid) {
                candidates.push((pid, None));
            }
            continue;
        };
        if info.pgid != pgid {
            continue;
        }
        if info.has_exited() {
            exited += 1;
            continue;
        }
        candidates.push((pid, Some(info)));
    }
    // A group the probe finds alive must show at least one member, and a
    // process that has exited counts as one it saw.
    let incomplete = candidates.is_empty() && exited == 0;
    Ok(group_listing(
        pgid,
        candidates,
        incomplete,
        describe,
        |pid, info| {
            let mut name = [0 as c_char; 1024];
            let name_len =
                unsafe { proc_name(pid as c_int, name.as_mut_ptr().cast(), name.len() as u32) };
            let comm = if name_len > 0 {
                unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned()
            } else {
                info.as_ref()
                    .map(|info| info.comm.clone())
                    .unwrap_or_else(|| "?".to_string())
            };
            let args = macos_argv(pid).unwrap_or_default();
            let argv0 = safe_argv0(args.first().filter(|value| !value.is_empty()), &comm);
            Some(LiveDescendant {
                pid,
                command: shown_command(&comm, arguments_may_be_present(&args)),
                comm: safe_name(&comm),
                argv0,
                user: info.map(|info| user_name(info.ruid)),
            })
        },
    ))
}

#[cfg(target_os = "macos")]
use aft_base::fs_lock::macos_kinfo;
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
use aft_base::fs_lock::SZOMB;
#[cfg(all(test, target_os = "macos"))]
use aft_base::fs_lock::{MacosKinfo, P_WEXIT};

#[cfg(target_os = "macos")]
fn macos_argv(pid: u32) -> Option<Vec<String>> {
    const CTL_KERN: libc::c_int = 1;
    const KERN_PROCARGS2: libc::c_int = 49;
    // Two are enough to tell whether there are arguments beyond the program
    // name; their text is never kept.
    const MAX_ARGS: usize = 2;
    let mut mib = [CTL_KERN, KERN_PROCARGS2, i32::try_from(pid).ok()?];
    let mut size = 0_usize;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size <= std::mem::size_of::<libc::c_int>()
    {
        return None;
    }
    let mut bytes = vec![0_u8; size];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    bytes.truncate(size);
    // Layout: argc (int), the executable path, NUL padding, then argc
    // NUL-terminated arguments followed by the environment.
    let int_size = std::mem::size_of::<libc::c_int>();
    let argc = libc::c_int::from_ne_bytes(bytes.get(..int_size)?.try_into().ok()?);
    let mut cursor = int_size;
    cursor += bytes.get(cursor..)?.iter().position(|byte| *byte == 0)?;
    while bytes.get(cursor).is_some_and(|byte| *byte == 0) {
        cursor += 1;
    }
    let mut args = Vec::new();
    while args.len() < usize::try_from(argc).unwrap_or(0).min(MAX_ARGS) && cursor < bytes.len() {
        let end = cursor
            + bytes[cursor..]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(bytes.len() - cursor);
        args.push(String::from_utf8_lossy(&bytes[cursor..end]).into_owned());
        cursor = end + 1;
    }
    (!args.is_empty()).then_some(args)
}

/// Whether a process exists, including one owned by another user.
#[cfg(target_os = "macos")]
fn macos_pid_exists(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    (unsafe { libc::kill(pid, 0) } == 0)
        || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
pub fn terminate_process(child: &mut Child) {
    let pgid = child.id() as i32;
    terminate_pgid(pgid, Some(child));
}

/// Start a non-PTY child in a new session before exec. The bridge can inherit a
/// harness's controlling terminal even though the child uses pipe-backed stdio;
/// an interactive shell could otherwise perform job control against that terminal.
#[cfg(unix)]
#[doc(hidden)]
pub fn start_new_session(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(unix)]
pub fn terminate_pgid(pgid: i32, mut child: Option<&mut Child>) {
    terminate_pgid_with(pgid, || {
        child
            .as_deref_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
    });
}

#[cfg(unix)]
#[doc(hidden)]
pub fn terminate_pgid_with(pgid: i32, mut reap_leader: impl FnMut() -> bool) {
    terminate_pgid_until(pgid, || {
        // Reap our wrapper before probing: signal 0 still sees zombies. Its
        // exit alone says nothing about the command's descendants, which need
        // the rest of the grace period to finish their TERM handlers.
        reap_leader();
        if termination_group_exited(pgid) {
            GraceCheck::GroupGone
        } else {
            GraceCheck::Running
        }
    });
}

/// What one check during the SIGTERM grace period found.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraceCheck {
    /// Keep waiting.
    Running,
    /// The whole group was confirmed gone. Its id is free for the kernel to
    /// hand to an unrelated process group, so it must not be signalled again.
    GroupGone,
}

/// Whether the grace period's last check still calls for a group SIGKILL.
#[cfg(unix)]
fn group_kill_needed(last_check: GraceCheck) -> bool {
    last_check != GraceCheck::GroupGone
}

#[cfg(all(test, unix))]
mod grace_tests {
    use super::*;

    #[test]
    fn group_kill_is_skipped_only_once_the_group_is_confirmed_gone() {
        assert!(group_kill_needed(GraceCheck::Running));
        assert!(!group_kill_needed(GraceCheck::GroupGone));
    }
}

#[cfg(unix)]
fn terminate_pgid_until(pgid: i32, check: impl FnMut() -> GraceCheck) {
    terminate_proven_pgid_until(pgid, check, || true);
}

/// How far a termination of a process group whose number had to be proven
/// the task's own went.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupTermination {
    /// TERM was sent, then KILL unless the group was seen gone first.
    Signalled,
    /// Nothing proved the group was still the task's, so nothing was sent.
    Refused,
    /// TERM was sent, but by the end of the grace period nothing proved the
    /// group was still the task's, so the KILL was withheld.
    KillWithheld,
}

/// SIGTERM a process group, wait the grace period, then SIGKILL it, asking
/// `proven` immediately before each signal whether the number still names the
/// task's group. A group number is free for reuse once every member exits, so
/// a check made earlier says nothing about the moment of the signal.
#[cfg(unix)]
pub fn terminate_proven_pgid(pgid: i32, proven: impl FnMut() -> bool) -> GroupTermination {
    terminate_proven_pgid_until(
        pgid,
        || {
            if termination_group_exited(pgid) {
                GraceCheck::GroupGone
            } else {
                GraceCheck::Running
            }
        },
        proven,
    )
}

#[cfg(unix)]
fn terminate_proven_pgid_until(
    pgid: i32,
    mut check: impl FnMut() -> GraceCheck,
    mut proven: impl FnMut() -> bool,
) -> GroupTermination {
    if !proven() {
        return GroupTermination::Refused;
    }
    #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
    test_hooks::signal_event(pgid, "group-term");
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
    let grace_started = Instant::now();
    let mut last_check = GraceCheck::Running;
    while grace_started.elapsed() < TERMINATE_GRACE {
        last_check = check();
        if last_check != GraceCheck::Running {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !group_kill_needed(last_check) {
        return GroupTermination::Signalled;
    }
    kill_proven_pgid(pgid, proven)
}

/// SIGKILL a process group if `proven` says, immediately before the signal,
/// that the number still names the task's group.
#[cfg(unix)]
pub fn kill_proven_pgid(pgid: i32, proven: impl FnOnce() -> bool) -> GroupTermination {
    #[cfg(any(test, feature = "test-support"))]
    if test_hooks::sigkill_denied(pgid) {
        return GroupTermination::Signalled;
    }
    if !proven() {
        return GroupTermination::KillWithheld;
    }
    #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
    test_hooks::signal_event(pgid, "group-kill");
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    GroupTermination::Signalled
}

/// Whether a process group has no live member left.
#[cfg(unix)]
pub fn group_exited(pgid: i32) -> bool {
    termination_group_exited(pgid)
}

/// Whether `pid` is a child of this process that has not been reaped yet.
/// Until it is reaped its pid, and the process group it leads, cannot be
/// given to another process. Checked without reaping it.
#[cfg(unix)]
pub fn child_unreaped(pid: u32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0
    }
}

/// Whether `pid` is a child of this process that still runs. Unlike a look into
/// `/proc`, this also sees a child that the system hides there: with the mount
/// option `hidepid`, one that forbids others to read its memory.
#[cfg(unix)]
pub fn child_running(pid: u32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `info` is a valid buffer, zeroed before the call. The kernel leaves
    // the process number in it zero if the child hasn't exited.
    unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0
            && info.assume_init().si_pid() == 0
    }
}

/// How many of `identities` are still the same running processes but no
/// longer in process group `pgid`: processes recorded for a task that a
/// signal to that group did not reach.
#[cfg(unix)]
pub fn running_outside_group(identities: &[ProcessIdentity], pgid: i32) -> usize {
    let mut seen = std::collections::HashSet::new();
    identities
        .iter()
        .filter(|identity| seen.insert(identity.pid))
        .filter(|identity| {
            ProcessIdentity::of(identity.pid).is_some_and(|current| identity.same_process(&current))
                && process_group_of(identity.pid).is_some_and(|group| group != pgid)
        })
        .count()
}

#[cfg(unix)]
fn termination_group_exited(pgid: i32) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // Orphans may remain zombies under their new parent even after our
        // direct child is reaped. The platform listings exclude exited members
        // and treat unreadable/incomplete listings conservatively.
        process_group_gone(pgid)
            || live_process_group_members(pgid).is_ok_and(|group| group.is_clean())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (unsafe { libc::killpg(pgid, 0) } == -1)
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(windows)]
pub fn terminate_process(child: &mut Child) {
    let _ = terminate_pid(child.id());
}

/// Run `taskkill /T /F` on `pid` and its process tree. Returns whether
/// taskkill reported success; it fails when it could not be run or could not
/// end the process (for example, access denied), so the caller must not
/// assume the process is gone.
#[cfg(windows)]
pub fn terminate_pid(pid: u32) -> bool {
    use crate::process_spawn::CommandExt as _;
    let pid = pid.to_string();
    Command::new("taskkill")
        .args(["/PID", &pid, "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status_locked()
        .is_ok_and(|status| status.success())
}

pub use aft_base::process_identity::is_process_alive;
use aft_base::process_identity::{probe_process, ProcessLiveness};

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::*;

    #[cfg(target_os = "linux")]
    fn wait_for_termination_file(path: &std::path::Path) {
        let started = Instant::now();
        while !path.exists() && started.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(path.exists(), "command did not create {}", path.display());
    }

    #[test]
    fn documented_termination_grace_matches_policy() {
        let comment = include_str!("process.rs")
            .lines()
            .find(|line| line.starts_with("/// Termination is graceful-first:"))
            .unwrap();
        assert!(comment.contains(&format!(
            "{}-second grace period",
            super::TERMINATE_GRACE.as_secs()
        )));
    }

    #[test]
    fn is_process_alive_returns_true_for_self() {
        assert!(super::is_process_alive(std::process::id()));
    }

    /// A group whose members all exit on SIGTERM is confirmed gone during the
    /// grace period. Its id may then belong to an unrelated group, so it must
    /// not receive the follow-up SIGKILL.
    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_pgid_sends_no_kill_after_group_is_confirmed_gone() {
        let root = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "touch ready; while :; do sleep 0.05; done"])
            .current_dir(root.path());
        start_new_session(&mut command);
        let mut child = command.spawn().unwrap();
        wait_for_termination_file(&root.path().join("ready"));
        let pgid = child.id() as i32;
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        test_hooks::with_signal_events(pgid, events.clone(), || terminate_process(&mut child));
        assert_eq!(*events.lock().unwrap(), vec!["group-term"]);
        let _ = child.wait();
    }

    /// A group leader that ignores SIGTERM and, once a line arrives on its
    /// stdin, starts a long `sleep` in the background, prints the sleep's pid
    /// and exits. Returns once the leader has installed its trap, with its
    /// stdin and its output. The leader stays an unreaped zombie until the
    /// caller waits for it, so the group number cannot be reused while a test
    /// inspects the group.
    #[cfg(target_os = "linux")]
    fn leader_that_forks_and_exits() -> (
        Child,
        std::process::ChildStdin,
        std::io::BufReader<std::process::ChildStdout>,
    ) {
        use std::io::BufRead;
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap '' TERM; echo ready; read go; sleep 30 & echo $!; exit 0",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        start_new_session(&mut command);
        let mut leader = command.spawn().unwrap();
        let go = leader.stdin.take().unwrap();
        let mut output = std::io::BufReader::new(leader.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n", "the leader did not start");
        (leader, go, output)
    }

    /// A pause for the walk of `/proc`: tell the leader to fork its child and
    /// exit, then block until it has exited, without reaping it. The fork
    /// therefore lands after the walk listed the process ids, and the walk
    /// later reads the leader as a zombie. Stores the forked child's pid in
    /// `forked`, which stays 0 if the pause never ran.
    #[cfg(target_os = "linux")]
    fn fork_and_exit_during_the_walk(
        leader: &Child,
        (mut go, mut output): (
            std::process::ChildStdin,
            std::io::BufReader<std::process::ChildStdout>,
        ),
        forked: std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) -> impl FnOnce() + 'static {
        use std::io::{BufRead, Write};
        let pid = leader.id();
        move || {
            go.write_all(b"go\n").unwrap();
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(waited, 0, "waiting for the leader to exit failed");
            let mut child = String::new();
            output.read_line(&mut child).unwrap();
            let child = child.trim().parse::<u32>().expect("the forked child's pid");
            forked.store(child, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A walk of `/proc` lists the process ids before it reads them. A child
    /// forked in between, by a member that then exits, is not in the walk;
    /// the walk reads only the exited leader. The group still has a running
    /// member, so the listing must not be clean.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_forked_during_the_walk_keeps_the_group_listed() {
        let (mut leader, go, output) = leader_that_forks_and_exits();
        let pgid = leader.id() as i32;
        let forked = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let pause = fork_and_exit_during_the_walk(&leader, (go, output), forked.clone());
        let listing = test_hooks::with_walk_pause(pause, || live_process_group_members(pgid));
        let child = forked.load(std::sync::atomic::Ordering::SeqCst);
        let child_running =
            child != 0 && !has_exited(child) && process_group_of(child) == Some(pgid);
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let _ = leader.wait();

        assert_ne!(child, 0, "the walk never paused");
        assert!(
            child_running,
            "the forked child should still run in the group"
        );
        let listing = listing.unwrap();
        assert!(
            !listing.is_clean(),
            "a group with a running member was listed as having none"
        );
        let listed = listing
            .identities
            .iter()
            .map(|identity| identity.pid)
            .collect::<Vec<_>>();
        assert_eq!(listed, vec![child]);
    }

    /// The same fork during the first check of the grace period: the group
    /// still has a member that ignores SIGTERM, so termination must not take
    /// the group as gone and must end with SIGKILL.
    #[cfg(target_os = "linux")]
    #[test]
    fn termination_kills_a_child_forked_during_the_walk() {
        let (mut leader, go, output) = leader_that_forks_and_exits();
        let pgid = leader.id() as i32;
        let forked = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let pause = fork_and_exit_during_the_walk(&leader, (go, output), forked.clone());
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let outcome = test_hooks::with_signal_events(pgid, events.clone(), || {
            test_hooks::with_walk_pause(pause, || terminate_proven_pgid(pgid, || true))
        });
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let _ = leader.wait();

        assert_ne!(
            forked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the walk never paused"
        );
        assert_eq!(outcome, GroupTermination::Signalled);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["group-term", "group-kill"],
            "SIGKILL was skipped while a member that ignores SIGTERM ran"
        );
    }
}

/// Check that a persisted PID still names the process instance launched for a task.
/// On platforms without process start-time inspection, a live PID is protected;
/// deleting a live task is worse than temporarily retaining a recycled PID.
pub fn is_recorded_process_alive(pid: u32, task_started_at_ms: u64) -> bool {
    recorded_process_probe(pid, task_started_at_ms).1
}

#[doc(hidden)]
pub fn recorded_process_liveness(pid: u32, task_started_at_ms: u64) -> ProcessLiveness {
    recorded_process_probe(pid, task_started_at_ms).0
}

fn recorded_process_probe(pid: u32, task_started_at_ms: u64) -> (ProcessLiveness, bool) {
    recorded_process_probe_with(probe_process(pid), task_started_at_ms, || {
        aft_base::process_identity::process_start_time_ms(pid)
    })
}

fn recorded_process_probe_with(
    probe: (ProcessLiveness, bool),
    task_started_at_ms: u64,
    start_time: impl FnOnce() -> Option<u64>,
) -> (ProcessLiveness, bool) {
    const PROCESS_START_GRACE_MS: u64 = 30_000;

    if !probe.1 {
        return probe;
    }
    match start_time() {
        None => (ProcessLiveness::Unknown, true),
        Some(started_at_ms)
            if started_at_ms <= task_started_at_ms.saturating_add(PROCESS_START_GRACE_MS) =>
        {
            (ProcessLiveness::Alive, true)
        }
        Some(_) => (ProcessLiveness::Gone, false),
    }
}

#[test]
fn recorded_process_probe_preserves_recovery_decisions() {
    use ProcessLiveness::{Alive, Gone, Unknown};
    for (probe, start, expected) in [
        ((Gone, false), None, (Gone, false)),
        ((Unknown, false), None, (Unknown, false)),
        ((Alive, true), None, (Unknown, true)),
        ((Alive, true), Some(31_000), (Alive, true)),
        ((Alive, true), Some(31_001), (Gone, false)),
    ] {
        assert_eq!(
            recorded_process_probe_with(probe, 1_000, || start),
            expected
        );
    }
}
#[cfg(target_os = "linux")]
#[test]
fn lifecycle_empty_group_avoids_proc_scan() {
    let mut command = std::process::Command::new("/bin/true");
    start_new_session(&mut command);
    let mut child = command.spawn().unwrap();
    let pgid = child.id() as i32;
    child.wait().unwrap();
    PROC_SCAN_COUNT.with(|count| count.set(0));
    assert!(linux_process_group_members(pgid, true, false)
        .unwrap()
        .is_clean());
    assert_eq!(
        PROC_SCAN_COUNT.with(std::cell::Cell::get),
        0,
        "empty group required a host-wide scan"
    );
}

/// The launcher's part of a group has as many system call filters as AFT, and the
/// command at least one more, also where AFT itself runs in a container with filters.
#[cfg(all(test, target_os = "linux"))]
#[test]
fn the_sandbox_launcher_proves_the_group_but_is_no_survivor() {
    use std::os::unix::process::CommandExt as _;
    let start = |filtered: bool| {
        let mut command = std::process::Command::new("/bin/sleep");
        // A name says nothing, so both take the launcher's.
        command.arg("60").arg0("sandbox-launch").process_group(0);
        if filtered {
            // SAFETY: the closure makes only system calls, with data of its own.
            unsafe {
                command.pre_exec(|| {
                    let mut filter = [libc::sock_filter {
                        code: (libc::BPF_RET | libc::BPF_K) as u16,
                        jt: 0,
                        jf: 0,
                        k: libc::SECCOMP_RET_ALLOW,
                    }];
                    let program = libc::sock_fprog {
                        len: 1,
                        filter: filter.as_mut_ptr(),
                    };
                    let one: libc::c_ulong = 1;
                    let mode = libc::SECCOMP_MODE_FILTER as libc::c_ulong;
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, one, 0, 0, 0) != 0
                        || libc::prctl(libc::PR_SET_SECCOMP, mode, &program) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                })
            };
        }
        // Returns once the program runs, so its filter is there.
        command.spawn().unwrap()
    };
    for (filtered, survivors) in [(false, 0), (true, 1)] {
        let mut child = start(filtered);
        let pgid = child.id() as i32;
        let listing = live_command_members(pgid).unwrap();
        assert_eq!(listing.members.len(), survivors, "{listing:?}");
        assert_eq!(listing.launchers, 1 - survivors, "{listing:?}");
        assert_eq!(listing.identities.len(), 1, "{listing:?}");
        assert_eq!(listing.shows_no_survivor(), survivors == 0, "{listing:?}");
        // Neither a kill nor a cleanup is done while either of them runs.
        assert!(!listing.is_clean() && !group_exited(pgid), "{listing:?}");
        // Every other check counts it like any process.
        let every = live_process_group_members(pgid).unwrap();
        assert_eq!((every.members.len(), every.launchers), (1, 0), "{every:?}");
        // SAFETY: the group belongs to the child, which hasn't been waited for.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        child.wait().unwrap();
    }
}

/// A stale reading of a process that has exited is recognised by its zombie
/// state, which is what keeps a kill from waiting for a process that is
/// already gone. The helper it needs reads `kinfo_proc`, so it lives in a
/// module of its own that is left out on other targets.
#[cfg(all(test, target_os = "macos"))]
mod macos_zombie_tests {
    use super::*;

    #[test]
    fn macos_kinfo_reports_a_zombie_as_exited() {
        let child = spawn_unreaped_zombie_for_test();
        let info = macos_kinfo(child.id()).expect("a zombie is still readable");
        assert_eq!(info.state, SZOMB, "the killed child must read as a zombie");
        assert!(info.has_exited(), "a zombie has exited");
        assert_eq!(info.exit_state(), aft_base::fs_lock::MacosExitState::Zombie);
        assert!(
            info.started_at_us.is_some(),
            "the zombie retains its birth time"
        );
        assert_ne!(
            info.flags & P_WEXIT,
            0,
            "a zombie's record still carries P_WEXIT, the bit the listing relies on"
        );
        let listing = live_process_group_members(child.id() as i32).expect("a listable group");
        assert!(
            listing.members.is_empty(),
            "a group of one zombie was reported live: {:?}",
            listing.members
        );
        drop(child);
    }
}

/// A process whose exit has started but which is not a zombie yet is not a
/// survivor. The kernel marks it with `P_WEXIT` first and only makes it a
/// zombie (`SZOMB`) later, and for a while its record still shows a running
/// state while `kill(pid, 0)` and `killpg(pgid, 0)` still succeed for it. The
/// listing must tell that process from a running one, or a kill keeps waiting
/// for a process that has already gone.
#[cfg(target_os = "macos")]
#[test]
fn an_exiting_process_counts_as_exited_before_it_is_a_zombie() {
    let exiting = MacosKinfo {
        comm: "sleep".into(),
        ruid: 0,
        pgid: 1,
        ppid: 1,
        state: 2, // SRUN
        flags: P_WEXIT,
        started_at_us: Some(1),
    };
    let running = MacosKinfo {
        state: 2,
        flags: 0,
        ..exiting.clone()
    };
    assert_eq!(
        exiting.exit_state(),
        aft_base::fs_lock::MacosExitState::Exiting
    );
    assert_eq!(
        running.exit_state(),
        aft_base::fs_lock::MacosExitState::NotExiting
    );
    assert!(
        exiting.has_exited(),
        "a record with P_WEXIT reports the process as gone"
    );
    assert!(
        !running.has_exited(),
        "a running process without P_WEXIT is a survivor"
    );
}

/// The `struct kinfo_proc` offsets AFT reads must match this process's own
/// command name, real user and process group.
#[cfg(target_os = "macos")]
#[test]
fn macos_kinfo_reads_this_process() {
    let info = macos_kinfo(std::process::id()).expect("own process info");
    assert_eq!(info.ruid, unsafe { libc::getuid() });
    assert_eq!(info.pgid, unsafe { libc::getpgrp() });
    assert_eq!(info.ppid, unsafe { libc::getppid() } as u32);
    assert_ne!(info.state, SZOMB, "the test process cannot be a zombie");
    assert!(!info.has_exited(), "the test process has not exited");
    assert_eq!(
        info.flags & P_WEXIT,
        0,
        "a running process carries no P_WEXIT"
    );
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_string_lossy();
    assert!(
        !info.comm.is_empty() && name.starts_with(&info.comm),
        "comm {:?} is not a prefix of {name:?}",
        info.comm
    );
}

/// Another user's process is a member AFT cannot signal, and the listing must
/// still include it. launchd (pid 1, owned by root) leads process group 1.
#[cfg(target_os = "macos")]
#[test]
fn macos_group_listing_includes_another_users_process() {
    let members = macos_process_group_members(1, true)
        .expect("group 1 can be listed")
        .members;
    let launchd = members
        .iter()
        .find(|member| member.pid == 1)
        .unwrap_or_else(|| panic!("launchd missing from its own group: {members:?}"));
    assert_eq!(launchd.user.as_deref(), Some("root"));
    assert_eq!(launchd.comm, "launchd");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_member_records_owner_and_executable_name_only() {
    let mut command = std::process::Command::new("sleep");
    command.arg("30");
    start_new_session(&mut command);
    let mut child = command.spawn().unwrap();
    let pgid = child.id() as i32;
    let members = linux_process_group_members(pgid, true, false);
    let _ = child.kill();
    let _ = child.wait();
    let GroupListing {
        members,
        omitted,
        incomplete,
        ..
    } = members.unwrap();
    assert!(!incomplete);
    assert_eq!(omitted, 0);
    assert_eq!(members.len(), 1, "{members:?}");
    assert_eq!(members[0].command.as_deref(), Some("sleep …"));
    assert_eq!(members[0].argv0, "sleep");
    assert_eq!(
        members[0].user.as_deref(),
        Some(user_name(unsafe { libc::getuid() }).as_str())
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shown_command_never_carries_arguments() {
    assert_eq!(shown_command("sleep", true).as_deref(), Some("sleep …"));
    assert_eq!(shown_command("sleep", false).as_deref(), Some("sleep"));
    assert_eq!(shown_command("  ", true), None);
    assert!(arguments_may_be_present(&[]));
    assert!(!arguments_may_be_present(&["sleep".into()]));
    assert!(arguments_may_be_present(&["sleep".into(), "30".into()]));
    // A rewritten process title keeps only its first word.
    assert_eq!(
        safe_argv0(Some(&"worker --token abc123".to_string()), "sh"),
        "worker"
    );
    assert_eq!(safe_argv0(None, "sh"), "sh");
    let long = "x".repeat(LIVE_DESCENDANT_NAME_CAP + 10);
    let cut = safe_name(&long);
    assert_eq!(cut.chars().count(), LIVE_DESCENDANT_NAME_CAP);
    assert!(cut.ends_with('…'));
    // Pattern masking still applies to the name itself.
    assert!(!safe_name("ghp_abcdefghijklmnopqrstuvwxyz0123").contains("ghp_abc"));
}

/// Describing stops at the cap; the members past it are counted, not read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bounded_members_stops_describing_at_the_cap() {
    let total = LIVE_DESCENDANT_CAP + 5;
    let candidates = (1..=total as u32).rev().map(|pid| (pid, ())).collect();
    let mut described = 0;
    let (members, omitted) = bounded_members(candidates, |pid, ()| {
        described += 1;
        Some(LiveDescendant {
            pid,
            comm: "sleep".into(),
            argv0: "sleep".into(),
            user: None,
            command: None,
        })
    });
    assert_eq!(described, LIVE_DESCENDANT_CAP);
    assert_eq!(members.len(), LIVE_DESCENDANT_CAP);
    assert_eq!(omitted, 5);
    assert_eq!(members.first().map(|member| member.pid), Some(1));
    assert_eq!(
        members.last().map(|member| member.pid),
        Some(LIVE_DESCENDANT_CAP as u32)
    );
}

/// One check keeps at most GROUP_IDENTITY_CAP identities, reads no start time
/// past the cap, and says when members were left out.
#[test]
fn capped_identities_keeps_every_member_up_to_the_cap() {
    let identity = |pid| Some(ProcessIdentity::from_epoch(pid, u64::from(pid)));
    let (identities, truncated) = capped_identities(1..21_u32, identity);
    assert_eq!(identities.len(), 20, "not limited to the members shown");
    assert!(!truncated);

    let mut read = 0;
    let (identities, truncated) = capped_identities(0..(GROUP_IDENTITY_CAP as u32 + 76), |pid| {
        read += 1;
        identity(pid)
    });
    assert_eq!(identities.len(), GROUP_IDENTITY_CAP);
    assert_eq!(read, GROUP_IDENTITY_CAP);
    assert!(truncated);
}

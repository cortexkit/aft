//! Best-effort observation of still-parented descendants before a stop (a time
//! limit, a kill, the end of a session) can reparent them. Only a chain of
//! parents that ends at the command's own process proves descent; neither a
//! session nor a process group does. Another command's processes are never
//! included: AFT starts each command itself, so none descends from another.

use super::{child_unreaped, macos_kinfo, ProcessIdentity, TimeoutCleanup};
use aft_base::process_identity::{probe_process, ProcessLiveness};
use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant, SystemTime};

// A limit for stalls, not a wait: typical walks took under 1 ms on the Mac
// builder, but a simulated 120 ms scheduling pause stretched to about 195 ms.
const WALK_BUDGET: Duration = Duration::from_millis(250);
const MAX_DEPTH: usize = 32;
const MAX_RECORDS: usize = 512;
const EXIT_BUDGET: Duration = Duration::from_millis(150);

#[link(name = "proc")]
extern "C" {
    fn proc_listchildpids(
        ppid: libc::pid_t,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Birth {
    pid: i32,
    started_at_us: u64,
}

struct Sample {
    birth: Birth,
    ppid: u32,
    pgid: i32,
    exited: bool,
}

fn read(pid: i32) -> Option<Sample> {
    let info = macos_kinfo(u32::try_from(pid).ok()?)?;
    Some(Sample {
        birth: Birth {
            pid,
            started_at_us: info.started_at_us?,
        },
        ppid: info.ppid,
        pgid: info.pgid,
        exited: info.has_exited(),
    })
}

struct Record {
    birth: Birth,
    /// The process group it was in when it was listed.
    pgid: i32,
    parent: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Unconfirmed {
    MissingLaunch,
    MissingChild,
    WrongChild,
    RootNotUnreaped,
    RootUnreadable,
    RootExited,
    RootBirthMismatch,
    RootReapedDuringRead,
    WalkBudget,
    RecordLimit,
    DepthLimit,
    ParentUnreadable,
    ChildListFailed,
    ChildListFull,
    ChildUnreadable,
    ChildParentMismatch,
    ParentLostAfterList,
    DuplicatePid,
    RecordedProcessUnreadable,
}

impl Unconfirmed {
    fn code(self) -> &'static str {
        match self {
            Self::MissingLaunch => "missing_launch",
            Self::MissingChild => "missing_child",
            Self::WrongChild => "wrong_child",
            Self::RootNotUnreaped => "root_not_unreaped",
            Self::RootUnreadable => "root_unreadable",
            Self::RootExited => "root_exited",
            Self::RootBirthMismatch => "root_birth_mismatch",
            Self::RootReapedDuringRead => "root_reaped_during_read",
            Self::WalkBudget => "walk_budget",
            Self::RecordLimit => "record_limit",
            Self::DepthLimit => "depth_limit",
            Self::ParentUnreadable => "parent_unreadable",
            Self::ChildListFailed => "child_list_failed",
            Self::ChildListFull => "child_list_full",
            Self::ChildUnreadable => "child_unreadable",
            Self::ChildParentMismatch => "child_parent_mismatch",
            Self::ParentLostAfterList => "parent_lost_after_list",
            Self::DuplicatePid => "duplicate_pid",
            Self::RecordedProcessUnreadable => "recorded_process_unreadable",
        }
    }
}

/// A listed child we could not tie to the tree. It can only be observed, never
/// signalled individually. Keep the birth if we could read it to detect reuse.
struct Unattributed {
    pid: i32,
    birth: Option<Birth>,
    reason: Unconfirmed,
}

#[derive(Default)]
pub struct Ledger {
    records: Vec<Record>,
    reasons: BTreeSet<Unconfirmed>,
    unattributed: Vec<Unattributed>,
}

impl Ledger {
    /// Begin from the saved identity of `child`, the pid of a child AFT started
    /// and has not reaped. An unreaped child pins the root PID while we compare
    /// the saved millisecond timestamp and obtain the kernel's full-resolution
    /// birth. A terminal's child is reaped by another thread, so the pin is
    /// checked on both sides of that read.
    pub fn capture(launch: Option<ProcessIdentity>, child: Option<u32>) -> Self {
        Self::capture_with(launch, child, || {})
    }

    fn capture_with(
        launch: Option<ProcessIdentity>,
        child: Option<u32>,
        after_root: impl FnOnce(),
    ) -> Self {
        #[cfg(feature = "test-hooks")]
        let unreadable = std::env::var_os("AFT_TEST_MACOS_TIMEOUT_ANCESTRY_UNREADABLE")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|pid| pid.trim().parse::<i32>().ok());
        #[cfg(not(feature = "test-hooks"))]
        let unreadable = None;
        let deadline = Instant::now() + WALK_BUDGET;
        let root = match read_root(launch, child) {
            Ok(root) => root,
            Err(reason) => {
                return Self {
                    reasons: BTreeSet::from([reason]),
                    ..Self::default()
                };
            }
        };
        after_root();
        Self::walk(
            root,
            deadline,
            |pid| (Some(pid) != unreadable).then(|| read(pid)).flatten(),
            |pid| {
                if Some(pid) == unreadable {
                    ProcessLiveness::Unknown
                } else {
                    probe_live(pid)
                }
            },
            list_child_pids,
        )
    }

    fn walk(
        root: Sample,
        deadline: Instant,
        read: impl Fn(i32) -> Option<Sample>,
        probe: impl Fn(i32) -> ProcessLiveness,
        list: impl Fn(i32, &mut [i32]) -> Option<(usize, u128)>,
    ) -> Self {
        let mut ledger = Self {
            records: vec![Record {
                birth: root.birth,
                pgid: root.pgid,
                parent: None,
            }],
            ..Self::default()
        };
        let mut seen = HashSet::from([root.birth.pid]);
        let mut pids = [0; MAX_RECORDS + 1];
        let mut cursor = 0;
        while cursor < ledger.records.len() {
            if let Some(reason) = walk_limit(Instant::now(), deadline, ledger.records.len()) {
                ledger.reasons.insert(reason);
                break;
            }
            let parent = ledger.records[cursor].birth;
            match liveness_with(parent, &read, &probe) {
                ProcessLiveness::Alive => {}
                state => {
                    if state == ProcessLiveness::Unknown {
                        ledger.reasons.insert(Unconfirmed::ParentUnreadable);
                    }
                    cursor += 1;
                    continue;
                }
            }
            let Some((children, listed_by_us)) = list(parent.pid, &mut pids)
                .and_then(|(count, now)| Some((pids.get(..count)?, now)))
            else {
                ledger.reasons.insert(Unconfirmed::ChildListFailed);
                cursor += 1;
                continue;
            };
            if children.len() == pids.len() {
                ledger.reasons.insert(Unconfirmed::ChildListFull);
            }
            if ledger.depth(cursor) == MAX_DEPTH && !children.is_empty() {
                ledger.reasons.insert(Unconfirmed::DepthLimit);
                cursor += 1;
                continue;
            }
            let mut verified = Vec::new();
            let mut mismatched = Vec::new();
            for &pid in children {
                if let Some(reason) = walk_limit(
                    Instant::now(),
                    deadline,
                    ledger.records.len() + verified.len(),
                ) {
                    ledger.reasons.insert(reason);
                    break;
                }
                match read(pid) {
                    Some(sample) if sample.ppid == parent.pid as u32 => {
                        verified.push(sample);
                    }
                    Some(sample) if !sample.exited => {
                        mismatched.push(sample.birth);
                    }
                    None if probe(pid) != ProcessLiveness::Gone => {
                        ledger.unattributed.push(Unattributed {
                            pid,
                            birth: None,
                            reason: Unconfirmed::ChildUnreadable,
                        });
                    }
                    _ => {}
                }
            }
            // If the parent vanished or changed while we sampled PPIDs,
            // none of these edges can be attributed to the recorded parent.
            if Instant::now() >= deadline {
                ledger.reasons.insert(Unconfirmed::WalkBudget);
                break;
            }
            let parent_live = liveness_with(parent, &read, &probe) == ProcessLiveness::Alive;
            for birth in mismatched {
                // A different PPID alone could mean a debugger adopted the
                // live child. A birth after the listing means PID reuse.
                if parent_live && u128::from(birth.started_at_us) > listed_by_us {
                    continue;
                }
                ledger.unattributed.push(Unattributed {
                    pid: birth.pid,
                    birth: Some(birth),
                    reason: Unconfirmed::ChildParentMismatch,
                });
            }
            if parent_live {
                for Sample { birth, pgid, .. } in verified {
                    if seen.insert(birth.pid) {
                        ledger.records.push(Record {
                            birth,
                            pgid,
                            parent: Some(cursor),
                        });
                    } else {
                        ledger.reasons.insert(Unconfirmed::DuplicatePid);
                    }
                }
            } else {
                ledger
                    .unattributed
                    .extend(verified.into_iter().filter_map(|sample| {
                        (!sample.exited).then_some(Unattributed {
                            pid: sample.birth.pid,
                            birth: Some(sample.birth),
                            reason: Unconfirmed::ParentLostAfterList,
                        })
                    }));
            }
            cursor += 1;
        }
        ledger
    }

    fn depth(&self, mut index: usize) -> usize {
        let mut depth = 0;
        while let Some(parent) = self.records[index].parent {
            depth += 1;
            index = parent;
        }
        depth
    }

    /// Whether the group kill alone can't end or account for everything this
    /// walk was meant to find: a descendant was outside `group`, or part of the
    /// tree could not be read.
    pub fn needs_more_than_group(&self, group: Option<i32>) -> bool {
        !self.reasons.is_empty()
            || !self.unattributed.is_empty()
            || self
                .records
                .iter()
                .any(|record| record.parent.is_some() && Some(record.pgid) != group)
    }

    /// The original group has already had its TERM grace period. Only stop
    /// descendants we can still identify outside it; the group kill owns the
    /// rest. Observe both sets, including processes for which delivery failed.
    pub fn stop_escaped(&self, group: i32) -> bool {
        let mut sent = false;
        for record in self
            .records
            .iter()
            .rev()
            .filter(|record| record.parent.is_some())
        {
            sent |= signal_if_escaped(record.birth, group, read, |pid| {
                // The caller has just rechecked the kernel birth. macOS does
                // not pin this PID between that read and the numeric syscall.
                unsafe { libc::kill(pid, libc::SIGKILL) == 0 }
            });
        }
        sent
    }

    pub fn observe(&self, sent: bool, task_id: &str) -> TimeoutCleanup {
        let (cleanup, reasons) = self.observe_with(sent, read, probe_live);
        report(task_id, &reasons, cleanup.observed_survivors);
        cleanup
    }

    fn observe_with(
        &self,
        sent: bool,
        read: impl Fn(i32) -> Option<Sample>,
        probe: impl Fn(i32) -> ProcessLiveness,
    ) -> (TimeoutCleanup, BTreeSet<Unconfirmed>) {
        let deadline = Instant::now() + EXIT_BUDGET;
        loop {
            let mut survivors = 0;
            let mut unknown = false;
            for record in &self.records {
                match liveness_with(record.birth, &read, &probe) {
                    ProcessLiveness::Gone => {}
                    ProcessLiveness::Alive => survivors += 1,
                    ProcessLiveness::Unknown => unknown = true,
                }
            }
            if !sent || survivors == 0 || Instant::now() >= deadline {
                let mut reasons = self.reasons.clone();
                if unknown {
                    reasons.insert(Unconfirmed::RecordedProcessUnreadable);
                }
                // The caller has settled the group. Recheck even candidates
                // that were in it in case one escaped before the signal.
                for child in &self.unattributed {
                    let state = match child.birth {
                        Some(birth) => liveness_with(birth, &read, &probe),
                        None => match read(child.pid) {
                            Some(sample) if sample.exited => ProcessLiveness::Gone,
                            _ => probe(child.pid),
                        },
                    };
                    if state != ProcessLiveness::Gone {
                        reasons.insert(child.reason);
                    }
                }
                return (
                    TimeoutCleanup {
                        incomplete: !reasons.is_empty(),
                        observed_survivors: survivors,
                    },
                    reasons,
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A recovered command no longer has a child that this AFT can inspect.
pub fn report_unchecked(task_id: &str) {
    report(task_id, &BTreeSet::from([Unconfirmed::MissingChild]), 0);
}

fn report(task_id: &str, reasons: &BTreeSet<Unconfirmed>, observed_survivors: usize) {
    if let Some(reason) = reasons.first() {
        tracing::warn!(
            task_id,
            reason = reason.code(),
            reasons = ?reasons,
            survivor_count = observed_survivors,
            "macOS stop could not account for all child processes"
        );
    }
}

fn read_root(launch: Option<ProcessIdentity>, child: Option<u32>) -> Result<Sample, Unconfirmed> {
    let launch = launch.ok_or(Unconfirmed::MissingLaunch)?;
    let child = child.ok_or(Unconfirmed::MissingChild)?;
    if child != launch.pid {
        return Err(Unconfirmed::WrongChild);
    }
    if !child_unreaped(child) {
        return Err(Unconfirmed::RootNotUnreaped);
    }
    let sample = read(child as i32).ok_or(Unconfirmed::RootUnreadable)?;
    if sample.exited {
        return Err(Unconfirmed::RootExited);
    }
    if sample.birth.started_at_us / 1_000 != launch.started_at_ms {
        return Err(Unconfirmed::RootBirthMismatch);
    }
    if !child_unreaped(child) {
        return Err(Unconfirmed::RootReapedDuringRead);
    }
    Ok(sample)
}

fn walk_limit(now: Instant, deadline: Instant, records: usize) -> Option<Unconfirmed> {
    if now >= deadline {
        Some(Unconfirmed::WalkBudget)
    } else if records == MAX_RECORDS {
        Some(Unconfirmed::RecordLimit)
    } else {
        None
    }
}

fn list_child_pids(parent: i32, pids: &mut [i32]) -> Option<(usize, u128)> {
    // SAFETY: libproc can write at most the byte length of this buffer.
    // Its return value is a count of PIDs, or -1 on failure.
    let count =
        unsafe { proc_listchildpids(parent, pids.as_mut_ptr().cast(), size_of_val(pids) as i32) };
    // Round up: the kernel records births at microsecond resolution. If there
    // is no usable clock reading, do not infer reuse from the timestamp.
    let listed_by_us = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(u128::MAX, |time| time.as_nanos().div_ceil(1_000));
    Some((usize::try_from(count).ok()?, listed_by_us))
}

fn signal_if_escaped(
    birth: Birth,
    group: i32,
    read: impl FnOnce(i32) -> Option<Sample>,
    signal: impl FnOnce(i32) -> bool,
) -> bool {
    read(birth.pid).is_some_and(|sample| {
        sample.birth == birth
            && !sample.exited
            && sample.pgid > 0
            && sample.pgid != group
            && signal(birth.pid)
    })
}

fn probe_live(pid: i32) -> ProcessLiveness {
    probe_process(pid as u32).0
}

fn liveness_with(
    birth: Birth,
    read: &impl Fn(i32) -> Option<Sample>,
    probe: &impl Fn(i32) -> ProcessLiveness,
) -> ProcessLiveness {
    match read(birth.pid) {
        Some(sample) if sample.birth != birth || sample.exited => ProcessLiveness::Gone,
        Some(_) => ProcessLiveness::Alive,
        None if probe(birth.pid) == ProcessLiveness::Gone => ProcessLiveness::Gone,
        None => ProcessLiveness::Unknown,
    }
}

#[cfg(test)]
#[path = "macos_ancestry_stress.rs"]
mod stress;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const ROOT: i32 = 10;
    const CHILD: i32 = 50;
    const LISTED_BY_US: u128 = 2_000;

    #[test]
    fn macos_timeout_ancestry_allows_a_scheduling_pause_but_still_bounds_stalls() {
        let start = Instant::now();
        let deadline = start + WALK_BUDGET;
        assert_eq!(
            walk_limit(start + Duration::from_millis(195), deadline, 1),
            None
        );
        assert_eq!(
            walk_limit(start + Duration::from_millis(250), deadline, 1),
            Some(Unconfirmed::WalkBudget)
        );
    }

    #[test]
    fn macos_timeout_ancestry_logs_one_reportable_reason_and_all_local_reasons() {
        let (_, lines) = crate::logging::capture_log_lines(|| {
            report("test-task", &BTreeSet::new(), 0);
            report(
                "test-task",
                &BTreeSet::from([
                    Unconfirmed::ChildUnreadable,
                    Unconfirmed::ChildParentMismatch,
                ]),
                1,
            );
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert!(line.contains("reason=child_unreadable"), "{line}");
        assert!(line.contains("survivor_count=1"), "{line}");
        assert!(line.contains("ChildParentMismatch"), "{line}");
    }

    fn sample(pid: i32, ppid: u32) -> Sample {
        Sample {
            birth: Birth {
                pid,
                started_at_us: 1_000,
            },
            ppid,
            pgid: ROOT,
            exited: false,
        }
    }

    fn one_child(
        read: impl Fn(i32) -> Option<Sample>,
        probe: impl Fn(i32) -> ProcessLiveness,
    ) -> Ledger {
        Ledger::walk(
            sample(ROOT, 1),
            Instant::now() + Duration::from_secs(30),
            read,
            probe,
            |parent, pids| {
                assert_eq!(parent, ROOT, "a lost child must not be listed");
                pids[0] = CHILD;
                Some((1, LISTED_BY_US))
            },
        )
    }

    fn reasons(
        ledger: &Ledger,
        read: impl Fn(i32) -> Option<Sample>,
        probe: impl Fn(i32) -> ProcessLiveness,
    ) -> BTreeSet<Unconfirmed> {
        let (cleanup, reasons) = ledger.observe_with(false, read, probe);
        assert_eq!(cleanup.incomplete, !reasons.is_empty());
        reasons
    }

    #[test]
    fn macos_timeout_ancestry_a_listed_child_that_exited_before_read_is_accounted_for() {
        let ledger = one_child(
            |pid| (pid == ROOT).then(|| sample(ROOT, 1)),
            |_| ProcessLiveness::Gone,
        );
        assert!(!ledger.needs_more_than_group(Some(ROOT)));
        assert_eq!(ledger.records.len(), 1);
    }

    #[test]
    fn macos_timeout_ancestry_a_live_unreadable_child_is_not_accounted_for() {
        let ledger = one_child(
            |pid| (pid == ROOT).then(|| sample(ROOT, 1)),
            |_| ProcessLiveness::Alive,
        );
        assert!(ledger.needs_more_than_group(Some(ROOT)));
        assert_eq!(ledger.records.len(), 1);
        assert_eq!(
            reasons(
                &ledger,
                |_| None,
                |pid| if pid == CHILD {
                    ProcessLiveness::Alive
                } else {
                    ProcessLiveness::Gone
                }
            ),
            BTreeSet::from([Unconfirmed::ChildUnreadable])
        );
        assert!(reasons(&ledger, |_| None, |_| ProcessLiveness::Gone).is_empty());
    }

    #[test]
    fn macos_timeout_ancestry_a_recorded_parent_that_exited_before_listing_is_accounted_for() {
        let child_read = Cell::new(false);
        let ledger = one_child(
            |pid| match pid {
                ROOT => Some(sample(ROOT, 1)),
                CHILD if !child_read.replace(true) => Some(sample(CHILD, ROOT as u32)),
                _ => None,
            },
            |_| ProcessLiveness::Gone,
        );
        assert_eq!(ledger.records.len(), 2);
        assert!(!ledger.needs_more_than_group(Some(ROOT)));
    }

    #[test]
    fn macos_timeout_ancestry_a_recorded_parent_that_cannot_be_read_stays_unconfirmed() {
        let child_read = Cell::new(false);
        let ledger = one_child(
            |pid| match pid {
                ROOT => Some(sample(ROOT, 1)),
                CHILD if !child_read.replace(true) => Some(sample(CHILD, ROOT as u32)),
                _ => None,
            },
            |_| ProcessLiveness::Alive,
        );
        assert_eq!(
            ledger.reasons,
            BTreeSet::from([Unconfirmed::ParentUnreadable])
        );
    }

    #[test]
    fn macos_timeout_ancestry_a_reused_child_pid_is_not_an_unaccounted_child() {
        let ledger = one_child(
            |pid| {
                if pid == ROOT {
                    Some(sample(ROOT, 1))
                } else {
                    let mut replacement = sample(CHILD, 1);
                    replacement.birth.started_at_us = LISTED_BY_US as u64 + 1;
                    Some(replacement)
                }
            },
            |_| ProcessLiveness::Alive,
        );
        assert_eq!(ledger.records.len(), 1);
        assert!(!ledger.needs_more_than_group(Some(ROOT)));
    }

    #[test]
    fn macos_timeout_ancestry_a_different_ppid_alone_does_not_prove_reuse() {
        let ledger = one_child(|pid| Some(sample(pid, 1)), |_| ProcessLiveness::Alive);
        assert_eq!(ledger.records.len(), 1);
        assert_eq!(
            reasons(
                &ledger,
                |pid| (pid == CHILD).then(|| sample(CHILD, 1)),
                |_| ProcessLiveness::Gone
            ),
            BTreeSet::from([Unconfirmed::ChildParentMismatch])
        );
    }

    #[test]
    fn macos_timeout_ancestry_a_child_of_a_lost_parent_is_checked_but_never_signalled() {
        let parent_read = Cell::new(false);
        let ledger = one_child(
            |pid| match pid {
                ROOT if !parent_read.replace(true) => Some(sample(ROOT, 1)),
                CHILD => Some(sample(CHILD, ROOT as u32)),
                _ => None,
            },
            |_| ProcessLiveness::Gone,
        );
        assert_eq!(
            ledger.records.len(),
            1,
            "unproven children are not signal targets"
        );
        assert!(ledger.needs_more_than_group(Some(ROOT)));
        for pgid in [ROOT, CHILD] {
            assert_eq!(
                reasons(
                    &ledger,
                    |pid| (pid == CHILD).then(|| Sample {
                        pgid,
                        ..sample(CHILD, 1)
                    }),
                    |_| ProcessLiveness::Gone
                ),
                BTreeSet::from([Unconfirmed::ParentLostAfterList]),
                "the post-stop check still sees the same process, in group {pgid}"
            );
        }
        assert!(reasons(&ledger, |_| None, |_| ProcessLiveness::Gone).is_empty());
    }

    #[test]
    fn macos_timeout_ancestry_a_lost_parent_with_no_live_children_is_accounted_for() {
        let parent_read = Cell::new(false);
        let ledger = one_child(
            |pid| match pid {
                ROOT if !parent_read.replace(true) => Some(sample(ROOT, 1)),
                CHILD => Some(Sample {
                    exited: true,
                    ..sample(CHILD, ROOT as u32)
                }),
                _ => None,
            },
            |_| ProcessLiveness::Gone,
        );
        assert_eq!(ledger.records.len(), 1);
        assert!(!ledger.needs_more_than_group(Some(ROOT)));
    }

    #[test]
    fn macos_timeout_ancestry_never_signals_a_reused_pid() {
        let original = Birth {
            pid: 50,
            started_at_us: 1_000,
        };
        let reused = Birth {
            started_at_us: 1_001,
            ..original
        };
        let read = |birth| {
            move |_| {
                Some(Sample {
                    birth,
                    ppid: 10,
                    pgid: 50,
                    exited: false,
                })
            }
        };
        assert!(signal_if_escaped(original, 10, read(original), |pid| pid == 50));
        assert!(!signal_if_escaped(original, 10, read(reused), |_| panic!(
            "signaled a reused PID"
        )));
    }
}

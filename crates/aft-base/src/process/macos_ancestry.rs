//! Best-effort observation of still-parented descendants before a stop (a time
//! limit, a kill, the end of a session) can reparent them. Only a chain of
//! parents that ends at the command's own process proves descent; neither a
//! session nor a process group does. Another command's processes are never
//! included: AFT starts each command itself, so none descends from another.

use super::{child_unreaped, macos_kinfo, ProcessIdentity, TimeoutCleanup};
use aft_base::process_identity::{probe_process, ProcessLiveness};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const WALK_BUDGET: Duration = Duration::from_millis(100);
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

#[derive(Default)]
pub struct Ledger {
    records: Vec<Record>,
    incomplete: bool,
}

impl Ledger {
    /// Begin from the saved identity of `child`, the pid of a child AFT started
    /// and has not reaped. An unreaped child pins the root PID while we compare
    /// the saved millisecond timestamp and obtain the kernel's full-resolution
    /// birth. A terminal's child is reaped by another thread, so the pin is
    /// checked on both sides of that read.
    pub fn capture(launch: Option<ProcessIdentity>, child: Option<u32>) -> Self {
        #[cfg(feature = "test-hooks")]
        let unreadable = std::env::var_os("AFT_TEST_MACOS_TIMEOUT_ANCESTRY_UNREADABLE")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|pid| pid.trim().parse::<i32>().ok());
        #[cfg(not(feature = "test-hooks"))]
        let unreadable = None;
        let deadline = Instant::now() + WALK_BUDGET;
        let root = launch.and_then(|launch| {
            if child? != launch.pid || !child_unreaped(launch.pid) {
                return None;
            }
            let sample = read(i32::try_from(launch.pid).ok()?)?;
            (!sample.exited
                && sample.birth.started_at_us / 1_000 == launch.started_at_ms
                && child_unreaped(launch.pid))
            .then_some(sample)
        });
        let Some(root) = root else {
            return Self {
                incomplete: true,
                ..Self::default()
            };
        };
        let mut ledger = Self {
            records: vec![Record {
                birth: root.birth,
                pgid: root.pgid,
                parent: None,
            }],
            incomplete: false,
        };
        let mut seen = HashSet::from([root.birth.pid]);
        let mut pids = [0; MAX_RECORDS + 1];
        let mut cursor = 0;
        while cursor < ledger.records.len() {
            if Instant::now() >= deadline || ledger.records.len() == MAX_RECORDS {
                ledger.incomplete = true;
                break;
            }
            let parent = ledger.records[cursor].birth;
            if Some(parent.pid) == unreadable || !is_live(parent) {
                ledger.incomplete = true;
                cursor += 1;
                continue;
            }
            // SAFETY: libproc can write at most the byte length of this buffer.
            // Its return value is a count of PIDs, or -1 on failure.
            let count = unsafe {
                proc_listchildpids(
                    parent.pid,
                    pids.as_mut_ptr().cast(),
                    size_of_val(&pids) as i32,
                )
            };
            let Some(children) = usize::try_from(count)
                .ok()
                .and_then(|count| pids.get(..count))
            else {
                ledger.incomplete = true;
                cursor += 1;
                continue;
            };
            if children.len() == pids.len() {
                ledger.incomplete = true;
            }
            if ledger.depth(cursor) == MAX_DEPTH && !children.is_empty() {
                ledger.incomplete = true;
                cursor += 1;
                continue;
            }
            let mut verified = Vec::new();
            for &pid in children {
                if Instant::now() >= deadline
                    || ledger.records.len() + verified.len() == MAX_RECORDS
                {
                    ledger.incomplete = true;
                    break;
                }
                if Some(pid) != unreadable {
                    if let Some(sample) =
                        read(pid).filter(|sample| sample.ppid == parent.pid as u32)
                    {
                        verified.push(sample);
                        continue;
                    }
                }
                ledger.incomplete = true;
            }
            // If the parent vanished or changed while we sampled PPIDs,
            // none of these edges can be attributed to the recorded parent.
            if Instant::now() >= deadline {
                ledger.incomplete = true;
                break;
            }
            if is_live(parent) {
                for Sample { birth, pgid, .. } in verified {
                    if seen.insert(birth.pid) {
                        ledger.records.push(Record {
                            birth,
                            pgid,
                            parent: Some(cursor),
                        });
                    } else {
                        ledger.incomplete = true;
                    }
                }
            } else {
                ledger.incomplete = true;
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
        self.incomplete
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

    pub fn observe(&self, sent: bool) -> TimeoutCleanup {
        let deadline = Instant::now() + EXIT_BUDGET;
        loop {
            let mut result = TimeoutCleanup {
                incomplete: self.incomplete,
                observed_survivors: 0,
            };
            for record in &self.records {
                match liveness(record.birth) {
                    ProcessLiveness::Gone => {}
                    ProcessLiveness::Alive => result.observed_survivors += 1,
                    ProcessLiveness::Unknown => result.incomplete = true,
                }
            }
            if !sent || result.observed_survivors == 0 || Instant::now() >= deadline {
                return result;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn is_live(birth: Birth) -> bool {
    read(birth.pid).is_some_and(|sample| sample.birth == birth && !sample.exited)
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

fn liveness(birth: Birth) -> ProcessLiveness {
    match read(birth.pid) {
        Some(sample) if sample.birth != birth || sample.exited => ProcessLiveness::Gone,
        Some(_) => ProcessLiveness::Alive,
        None if probe_process(birth.pid as u32).0 == ProcessLiveness::Gone => ProcessLiveness::Gone,
        None => ProcessLiveness::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

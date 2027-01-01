//! This is an accident guard, not a security boundary: errors and timeouts
//! leave the command to its normal checks, and the process set can change.
//! An orphan is not protected unless a saved identity, group or task cgroup
//! still proves its owner.

use super::{scope_for_spawn, task_records::ScopeKey, BgTaskRegistry};
use crate::bash_background::{TaskIdentity, TaskIdentityAuth};
use crate::bash_permissions::unsafe_kill::{self, Lookup, Platform};
use crate::process_spawn::CommandExt as _;
use aft_base::process::by_name::{self, Process};
use aft_base::process_identity::ProcessIdentity;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_secs(1);

pub(in crate::bash_background) fn refusal(
    source: &str,
    session: &str,
    registry: &BgTaskRegistry,
    plan: &crate::sandbox_spawn::SpawnPlan,
) -> Option<String> {
    let lookups = unsafe_kill::lookups(source, Platform::host()?);
    if lookups.is_empty() || plan.confines_signals() {
        return None;
    }
    let started = Instant::now();
    let caller = Caller {
        session: session.to_owned(),
        identity: TaskIdentity::current(),
        scope: scope_for_spawn().as_ref().map(ScopeKey::from_stamp),
    };
    let registry = registry.clone();
    let message = bounded(started + BUDGET, move |deadline| {
        let owners = Owners::read(&registry, &caller, deadline)?;
        for lookup in lookups {
            if let Some(message) = check(lookup, &owners, deadline) {
                return Some(message);
            }
        }
        None
    });
    tracing::debug!(
        elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0,
        "checked shell signal targets"
    );
    message
}

fn bounded<T: Send + 'static>(
    deadline: Instant,
    check: impl FnOnce(Instant) -> Option<T> + Send + 'static,
) -> Option<T> {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("aft-signal-targets".into())
        .spawn(move || {
            let _ = send.send(check(deadline));
        })
        .ok()?;
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

struct Caller {
    session: String,
    identity: Option<TaskIdentity>,
    scope: Option<ScopeKey>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Caller,
    ForeignTask,
    Service,
}

#[derive(Default)]
struct Owners {
    tasks: HashMap<u32, (ProcessIdentity, Owner)>,
    groups: HashMap<i32, (ProcessIdentity, Owner)>,
    #[cfg(target_os = "linux")]
    cgroups: HashMap<String, Owner>,
    daemon: Option<ProcessIdentity>,
    aft: Option<ProcessIdentity>,
}

impl Owners {
    fn read(registry: &BgTaskRegistry, caller: &Caller, deadline: Instant) -> Option<Self> {
        let mut owners = Self::default();
        let task_proofs = {
            let entries = registry.inner.tasks.try_lock().ok()?;
            let mut proofs = Vec::new();
            for task in entries.values() {
                if Instant::now() >= deadline {
                    return None;
                }
                let state = task.state.try_lock().ok()?;
                let metadata = &state.metadata;
                if metadata.pgid.is_none() && metadata.child_pid.is_none() {
                    continue;
                }
                let own = caller.session == task.session_id
                    && caller
                        .identity
                        .as_ref()
                        .zip(registry.task_effective_owner(task))
                        .is_none_or(|(a, b)| a.matches_owner(&b))
                    && caller
                        .scope
                        .as_ref()
                        .zip(task.scope_key.as_ref())
                        .is_none_or(|(a, b)| a == b);
                let owner = if own {
                    Owner::Caller
                } else {
                    Owner::ForeignTask
                };
                let mut seeds = metadata.group_member_identities.clone();
                seeds.extend(
                    metadata
                        .child_pid
                        .and_then(|pid| metadata.child_identity(pid)),
                );
                #[cfg(target_os = "linux")]
                owners.cgroups.insert(task.task_id.clone(), owner);
                proofs.push((owner, metadata.pgid, seeds));
            }
            proofs
        };
        for (owner, group, seeds) in task_proofs {
            for seed in seeds {
                if Instant::now() >= deadline {
                    return None;
                }
                if let Some(process) =
                    Process::read(seed.pid).filter(|p| p.identity.same_process(&seed))
                {
                    if group == Some(process.group) && process.group > 0 {
                        owners.groups.insert(process.group, (seed.clone(), owner));
                    }
                    owners.tasks.insert(seed.pid, (seed, owner));
                }
            }
        }
        owners.aft = ProcessIdentity::of(std::process::id());
        owners.daemon = daemon_parent();
        Some(owners)
    }

    fn classify(&self, mut process: Process, deadline: Instant) -> Option<Owner> {
        let mut seen = HashSet::new();
        loop {
            let identity = &process.identity;
            if !seen.insert(identity.pid) || Instant::now() >= deadline {
                return None;
            }
            if let Some((_, owner)) = self
                .tasks
                .get(&identity.pid)
                .filter(|(seed, _)| identity.same_process(seed))
            {
                return Some(*owner);
            }
            #[cfg(target_os = "linux")]
            if !self.cgroups.is_empty() {
                if let Some(owner) = super::super::task_scope::task_scope_id_for_pid(identity.pid)
                    .as_ref()
                    .and_then(|task| self.cgroups.get(task))
                {
                    return Some(*owner);
                }
            }
            if let Some((_, owner)) = self
                .groups
                .get(&process.group)
                .filter(|(seed, _)| aft_base::process::is_running_in_group(seed, process.group))
            {
                return Some(*owner);
            }
            if self
                .daemon
                .as_ref()
                .is_some_and(|daemon| identity.same_process(daemon))
            {
                return Some(Owner::Service);
            }
            let parent = Process::read(process.parent)?;
            // Confirm the child is still the same process and still has this
            // parent, not a process reusing the numeric parent ID after exit.
            if !Process::read(identity.pid).is_some_and(|live| {
                live.parent == process.parent && live.identity.same_process(identity)
            }) {
                return None;
            }
            process = parent;
        }
    }
}

fn daemon_parent() -> Option<ProcessIdentity> {
    let parent = u32::try_from(unsafe { libc::getppid() })
        .ok()
        .filter(|pid| *pid > 1)?;
    let reported = std::env::var("SUBC_DAEMON_PID")
        .ok()
        .and_then(|pid| pid.parse().ok());
    if reported != Some(parent) && !aft_base::launch_nonce::was_captured() {
        return None;
    }
    let identity = ProcessIdentity::of(parent)?;
    (unsafe { libc::getppid() } as u32 == parent).then_some(identity)
}

fn check(lookup: Lookup, owners: &Owners, deadline: Instant) -> Option<String> {
    if Instant::now() >= deadline {
        return None;
    }
    let (program, pattern, pids, names) = match lookup {
        Lookup::Pgrep { args, pattern } => ("pkill", pattern, pgrep(&args, deadline)?, None),
        Lookup::Killall { names } => ("killall", names.join(" "), by_name::pids()?, Some(names)),
    };
    let mut tasks = 0;
    let mut service = false;
    for pid in pids {
        if Instant::now() >= deadline {
            return None;
        }
        let Some(process) = Process::read(pid) else {
            continue;
        };
        if names
            .as_ref()
            .is_some_and(|names| !process.matches_killall(names))
        {
            continue;
        }
        let identity = process.identity.clone();
        let owner = if owners
            .aft
            .as_ref()
            .is_some_and(|aft| identity.same_process(aft))
        {
            Some(Owner::Service)
        } else {
            owners.classify(process, deadline)
        };
        if !owner.is_some_and(|owner| owner != Owner::Caller)
            || !ProcessIdentity::of(pid).is_some_and(|live| live.same_process(&identity))
        {
            continue;
        }
        match owner {
            Some(Owner::Service) => service = true,
            Some(Owner::ForeignTask) => tasks += 1,
            _ => {}
        }
    }
    let target = match (service, tasks) {
        (true, _) => "a CortexKit service".into(),
        (false, 0) => return None,
        (false, 1) => "a running command of another agent".into(),
        (false, n) => format!("{n} running commands of other agents"),
    };
    let selector = if pattern.is_empty() {
        "the options".into()
    } else {
        format!("`{pattern}`")
    };
    Some(format!("AFT stopped this {program} before it ran: {selector} would also match {target}. End your own process by its number, or use a pattern that only your own program has."))
}

fn pgrep(args: &[String], deadline: Instant) -> Option<Vec<u32>> {
    // A fixed system executable and argv, never a shell or a user-supplied
    // executable. Only PIDs are read; even a lookup error prints no argv.
    let mut child = Command::new("/usr/bin/pgrep")
        .env_clear()
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn_locked()
        .ok()?;
    let pids = (|| {
        let mut stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return None;
        }
        let mut output = Vec::new();
        let mut buffer = [0; 4096];
        while Instant::now() < deadline {
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().ok()? {
                        if status.code() == Some(1) {
                            return Some(Vec::new());
                        }
                        if !status.success() {
                            return None;
                        }
                        return std::str::from_utf8(&output)
                            .ok()?
                            .lines()
                            .map(|line| line.trim().parse().ok())
                            .collect();
                    }
                }
                Ok(n) => {
                    output.extend_from_slice(&buffer[..n]);
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    })();
    if pids.is_none() {
        // This is the child we just spawned, not one of the matched processes.
        let _ = child.kill();
        let _ = child.wait();
    }
    pids
}

#[cfg(test)]
mod tests {
    use super::{bounded, Duration, Instant};

    #[test]
    fn unsafe_kill_lookup_failure_or_deadline_is_not_a_refusal() {
        let budget = Duration::from_millis(15);
        assert_eq!(bounded(Instant::now() + budget, |_| None::<String>), None);

        // Keep a would-be refusal pending until after the caller resumes.
        let (resume, wait) = std::sync::mpsc::channel();
        assert_eq!(
            bounded(Instant::now() + budget, move |_| {
                wait.recv().unwrap();
                Some("late refusal")
            }),
            None
        );
        resume.send(()).unwrap();
    }
}

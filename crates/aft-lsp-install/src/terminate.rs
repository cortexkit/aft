use std::io;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant as WallTime};

use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::time::{self, Instant};

#[path = "terminate/platform.rs"]
mod platform;
use platform::Group;

pub(crate) const QUARANTINE_REASON: &str =
    "install blocked after unconfirmed npm termination; restart the host to retry";
const GRACE: Duration = Duration::from_secs(5);
const EXIT_BUDGET: Duration = Duration::from_millis(450);
const POLL: Duration = Duration::from_millis(25);

struct Registry {
    stopping: bool,
    running: Vec<Arc<Mutex<Process>>>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    stopping: false,
    running: Vec::new(),
});

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn forget(process: &Arc<Mutex<Process>>) {
    lock(&REGISTRY)
        .running
        .retain(|entry| !Arc::ptr_eq(entry, process));
}

/// Stop accepting installer children and kill all registered trees before AFT exits.
/// No runtime or installer coordinator needs to be alive for this to work.
pub(crate) fn shutdown() {
    let deadline = WallTime::now() + EXIT_BUDGET;
    let mut running = {
        // Spawn and registration are one operation as far as shutdown is concerned.
        let mut registry = lock(&REGISTRY);
        registry.stopping = true;
        registry.running.clone()
    };
    for process in &running {
        lock(process).signal(false);
    }
    while !running.is_empty() {
        running.retain(|process| !finish(process).is_ok_and(|status| status.is_some()));
        let remaining = deadline.saturating_duration_since(WallTime::now());
        if running.is_empty() || remaining.is_zero() {
            break;
        }
        std::thread::sleep(POLL.min(remaining));
    }
}

pub(crate) async fn cancelled(check: impl Fn() -> bool) {
    while !check() {
        time::sleep(POLL).await;
    }
}

pub(crate) struct Tree(Arc<Mutex<Process>>);

struct Process {
    group: Option<Group>,
    child: Child,
}

impl Process {
    fn signal(&mut self, polite: bool) {
        if let Some(group) = &self.group {
            group.signal(&mut self.child, polite);
        }
    }
}

fn finish(process: &Arc<Mutex<Process>>) -> io::Result<Option<ExitStatus>> {
    let status = {
        let mut process = lock(process);
        let Process { group, child } = &mut *process;
        if let Some(active) = group {
            if active.leader_exit(child)?.is_none() || !active.is_empty() {
                return Ok(None);
            }
            // Stop targeting this group before reaping can release the leader PID.
            *group = None;
        }
        child.try_wait()
    };
    forget(process);
    status
}

impl Tree {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        Self::spawn_prepared(command, || Ok(|| Ok(())))
    }

    pub(crate) fn spawn_prepared<R>(
        command: &mut Command,
        prepare: impl FnOnce() -> io::Result<R>,
    ) -> io::Result<Self>
    where
        R: FnOnce() -> io::Result<()>,
    {
        let mut registry = lock(&REGISTRY);
        if registry.stopping {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "installer is shutting down",
            ));
        }
        let rollback = prepare()?;
        let (group, child) = match Group::spawn(command) {
            Ok(started) => started,
            Err(error) => {
                rollback()?;
                return Err(error);
            }
        };
        let process = Arc::new(Mutex::new(Process {
            group: Some(group),
            child,
        }));
        registry.running.push(Arc::clone(&process));
        Ok(Self(process))
    }

    pub(crate) fn take_output(&self) -> (ChildStdout, ChildStderr) {
        let mut process = lock(&self.0);
        (
            process.child.stdout.take().expect("piped stdout"),
            process.child.stderr.take().expect("piped stderr"),
        )
    }

    pub(crate) async fn wait_leader(&self) -> io::Result<ExitStatus> {
        loop {
            let status = {
                let mut process = lock(&self.0);
                let Process { group, child } = &mut *process;
                match group {
                    Some(group) => group.leader_exit(child)?,
                    None => child.try_wait()?,
                }
            };
            if let Some(status) = status {
                return Ok(status);
            }
            time::sleep(POLL).await;
        }
    }

    pub(crate) fn try_finish(&self) -> io::Result<Option<ExitStatus>> {
        finish(&self.0)
    }

    pub(crate) async fn wait_for_exit(&self, deadline: Instant) -> bool {
        loop {
            if self.try_finish().is_ok_and(|status| status.is_some()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            time::sleep_until((Instant::now() + POLL).min(deadline)).await;
        }
    }

    pub(crate) async fn terminate(&self, polite: bool) -> bool {
        if polite && cfg!(unix) {
            lock(&self.0).signal(true);
            if self.wait_for_exit(Instant::now() + GRACE).await {
                return true;
            }
        }
        lock(&self.0).signal(false);
        let grace = if polite { GRACE } else { EXIT_BUDGET };
        self.wait_for_exit(Instant::now() + grace).await
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // If a task was dropped, keep the child owned by the registry until
        // a confirmed exit. Dropping the child here could reap its leader.
        lock(&self.0).signal(false);
        let _ = self.try_finish();
    }
}

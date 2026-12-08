#[cfg(unix)]
use std::io;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time;
#[cfg(unix)]
use tokio::time::Instant;

pub(crate) const QUARANTINE_REASON: &str =
    "install blocked after unconfirmed npm termination; restart the host to retry";
const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(25);

pub(crate) fn configure(command: &mut Command) {
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

pub(crate) async fn cancelled(check: impl Fn() -> bool) {
    while !check() {
        time::sleep(POLL).await;
    }
}

/// Capture the PID before waiting, because `Child::id` disappears on exit.
pub(crate) struct Tree(pub(crate) u32);

impl Tree {
    pub(crate) fn needs_cleanup(&self) -> bool {
        #[cfg(unix)]
        {
            // An error other than ESRCH is not proof the group has exited.
            !matches!(self.signal(0), Ok(false))
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        // The child was started in its own group; signal only that group.
        if unsafe { libc::kill(-(self.0 as libc::pid_t), signal) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    #[cfg(unix)]
    async fn confirm(&self, child: &mut Child, deadline: Instant) -> bool {
        loop {
            if matches!(child.try_wait(), Ok(Some(_))) && !self.needs_cleanup() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            time::sleep_until((Instant::now() + POLL).min(deadline)).await;
        }
    }

    #[cfg(unix)]
    pub(crate) async fn terminate(&self, child: &mut Child, polite: bool) -> bool {
        if polite {
            let _ = self.signal(libc::SIGTERM);
            if self.confirm(child, Instant::now() + GRACE).await {
                return true;
            }
        }
        let _ = self.signal(libc::SIGKILL);
        let grace = if polite {
            GRACE
        } else {
            Duration::from_millis(500)
        };
        self.confirm(child, Instant::now() + grace).await
    }

    #[cfg(windows)]
    pub(crate) async fn terminate(&self, child: &mut Child, polite: bool) -> bool {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let taskkill = std::path::PathBuf::from(system).join("System32/taskkill.exe");
        let mut killer = Command::new(taskkill);
        configure(&mut killer);
        killer
            .args(["/pid", &self.0.to_string(), "/t", "/f"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let grace = if polite {
            GRACE
        } else {
            Duration::from_millis(500)
        };
        let result = time::timeout(grace, async {
            let status = killer.status().await?;
            if status.success() {
                child.wait().await.map(|_| true)
            } else {
                // A successful natural exit can win the race with taskkill.
                child
                    .try_wait()
                    .map(|status| status.is_some_and(|status| status.success()))
            }
        })
        .await;
        matches!(result, Ok(Ok(true)))
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) async fn terminate(&self, _child: &mut Child, _polite: bool) -> bool {
        false
    }
}

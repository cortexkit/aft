#[cfg(windows)]
#[path = "windows.rs"]
mod windows;
#[cfg(windows)]
pub(super) use windows::Group;

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use tokio::process::{Child, Command};

    pub(crate) struct Group(libc::pid_t);

    impl Group {
        pub(crate) fn spawn(command: &mut Command) -> io::Result<(Self, Child)> {
            let child = command.process_group(0).spawn()?;
            Ok((
                Self(child.id().expect("new installer child has a PID") as libc::pid_t),
                child,
            ))
        }

        pub(crate) fn leader_exit(&self, _child: &mut Child) -> io::Result<Option<ExitStatus>> {
            // WNOWAIT preserves the leader PID even after its exit, so the
            // group number cannot be reused while we still target the group.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.0 as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if waited != 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::Interrupted {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            if unsafe { info.si_pid() } == 0 {
                return Ok(None);
            }
            let status = unsafe { info.si_status() };
            let raw = match info.si_code {
                libc::CLD_EXITED => status << 8,
                libc::CLD_DUMPED => status | 0x80,
                _ => status,
            };
            Ok(Some(ExitStatus::from_raw(raw)))
        }

        pub(crate) fn is_empty(&self) -> bool {
            aft_base::process::process_group_is_clean(self.0)
        }

        pub(crate) fn signal(&self, _child: &mut Child, polite: bool) {
            let signal = if polite { libc::SIGTERM } else { libc::SIGKILL };
            // Only a group created by spawn above can reach this call, and only
            // while its leader remains owned and unreaped.
            unsafe { libc::killpg(self.0, signal) };
        }
    }
}

#[cfg(unix)]
pub(super) use unix::Group;

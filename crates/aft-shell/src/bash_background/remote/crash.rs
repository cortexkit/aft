//! Tells from the end of a job whether its command crashed.
//!
//! A build server starts the command with `bash -c`, on Windows with Git Bash.
//! So a crash seldom ends the job's own process: the shell sees a program end by
//! a signal and then exits normally, with 128 plus the number of that signal.

use crate::exec_remote::types::{Outcome, Platform, TerminalRecord};

/// Signals that a program gets for an error of its own. These have the same
/// meaning everywhere: SIGILL, SIGTRAP, SIGABRT, SIGFPE and SIGSEGV. Number 7 is
/// SIGBUS on Linux and an equally fatal SIGEMT elsewhere.
const CRASH_SIGNALS: [i64; 6] = [4, 5, 6, 7, 8, 11];

/// Whether the command, or a program that decided how it ended, crashed.
///
/// `false` isn't proof that nothing crashed. A script can go on after a crash,
/// and tools such as `make` exit with a code of their own. SIGKILL (137) and
/// SIGTERM (143) don't count: a script that stops its own helper program and
/// waits for it ends with them too, after all its files are written.
pub(super) fn crashed(record: &TerminalRecord, platform: Option<&Platform>) -> bool {
    let ended_by_crash = match record.outcome {
        Outcome::Exit { code } => shell_reports_crash(code.into(), platform),
        Outcome::WindowsExit { code } => {
            windows_error_status(code) || shell_reports_crash(code.into(), platform)
        }
        _ => false,
    };
    // The exit code of a pipeline is that of its last program. An earlier one can
    // have crashed while it wrote a file.
    let part_crashed = record
        .pipestatus
        .iter()
        .flatten()
        .any(|code| shell_reports_crash((*code).into(), platform));
    ended_by_crash || part_crashed
}

fn shell_reports_crash(code: i64, platform: Option<&Platform>) -> bool {
    let signal = code - 128;
    CRASH_SIGNALS.contains(&signal)
        || match platform {
            // SIGBUS and SIGSYS. On Linux these numbers are signals for a
            // program's own use.
            Some(Platform::Macos | Platform::Windows) => matches!(signal, 10 | 12),
            // SIGSYS. A job that names no platform runs on Linux.
            None | Some(Platform::Linux) => signal == 31,
            Some(_) => false,
        }
}

/// Whether Windows, or a program's runtime, ended the process because of an
/// error. The exit code is then a status of the severity "error". Its first
/// hexadecimal digit is `c` for statuses of Windows, such as an access violation
/// (`0xc0000005`), and `e` for those that a runtime defines, such as an unhandled
/// exception in .NET (`0xe0434352`) or C++ (`0xe06d7363`). A program's own codes,
/// also negative ones like `-1` (`0xffffffff`), start with neither.
fn windows_error_status(code: u32) -> bool {
    matches!(code >> 28, 0xc | 0xe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_remote::types::Uuid;

    fn shell_exit(code: i32, platform: Option<Platform>) -> bool {
        let job: Uuid = "0192a64a-1234-7000-8000-000000000001".parse().unwrap();
        let record = TerminalRecord::new(job, Outcome::Exit { code }, 1, 0, 0);
        crashed(&record, platform.as_ref())
    }

    #[test]
    fn a_shell_exit_code_is_a_crash_only_for_a_signal_that_means_one_there() {
        for platform in [None, Some(Platform::Linux), Some(Platform::Macos)] {
            for code in [132, 133, 134, 135, 136, 139] {
                assert!(shell_exit(code, platform.clone()), "{code} {platform:?}");
            }
            for code in [0, 1, 6, 11, 127, 128, 129, 130, 137, 141, 143, 255] {
                assert!(!shell_exit(code, platform.clone()), "{code} {platform:?}");
            }
        }
        // 138 is SIGBUS on a Mac and SIGUSR1 on Linux; 159 is SIGSYS on Linux
        // and SIGUSR2 on a Mac.
        assert!(shell_exit(138, Some(Platform::Macos)));
        assert!(!shell_exit(138, Some(Platform::Linux)));
        assert!(!shell_exit(159, Some(Platform::Macos)));
        assert!(shell_exit(159, Some(Platform::Linux)));
    }
}

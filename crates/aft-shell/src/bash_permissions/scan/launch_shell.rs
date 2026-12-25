//! The shell that will run the command, and how it splits a line.

use super::{
    super::{indirect::ShellSyntax, network_words::Dialect},
    ScanShell,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::bash_permissions) enum LaunchSyntax {
    Posix(ShellSyntax),
    PowerShell { legacy: bool },
}

/// Select the grammar, and keep path resolution in the same interpreter for
/// the duration of the scan.
pub(in crate::bash_permissions) fn with_launch_shell<T>(
    shell: ScanShell,
    scan: impl FnOnce(Option<LaunchSyntax>) -> T,
) -> T {
    // Paths are still read as this computer's Git Bash reads them, because the
    // questions are about this computer's files.
    #[cfg(windows)]
    if shell == ScanShell::BuildServer {
        return scan(Some(LaunchSyntax::Posix(ShellSyntax::Bash)));
    }
    let use_mxc_shell = shell == ScanShell::WindowsSandbox;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(shell) = crate::windows_shell::mxc::test_host::preferred_shell() {
        return with_windows_launch_shell(use_mxc_shell, Some(shell), scan);
    }
    #[cfg(windows)]
    {
        let preferred = if use_mxc_shell {
            None
        } else {
            crate::windows_shell::bash_tool_candidates(crate::bash_background::BashShell::Bash)
                .into_iter()
                .next()
        };
        with_windows_launch_shell(use_mxc_shell, preferred, scan)
    }
    #[cfg(not(windows))]
    {
        let _ = use_mxc_shell;
        scan(Some(LaunchSyntax::Posix(super::default_shell_syntax())))
    }
}

/// How the shell that the bash tool starts splits a line, or `None` when the
/// scanner has no reader for it.
pub(in crate::bash_permissions) fn with_launch_dialect<T>(
    shell: ScanShell,
    read: impl FnOnce(Option<Dialect>) -> T,
) -> T {
    with_launch_shell(shell, |syntax| {
        read(syntax.map(|syntax| match syntax {
            LaunchSyntax::Posix(_) => Dialect::Posix,
            LaunchSyntax::PowerShell { .. } => Dialect::PowerShell,
        }))
    })
}

#[cfg(any(windows, test, feature = "test-support"))]
fn with_windows_launch_shell<T>(
    use_mxc_shell: bool,
    preferred: Option<crate::windows_shell::WindowsShell>,
    scan: impl FnOnce(Option<LaunchSyntax>) -> T,
) -> T {
    let shell = if use_mxc_shell {
        crate::windows_shell::mxc::shell_for_launch(crate::bash_background::BashShell::Bash).ok()
    } else {
        preferred
    };
    let syntax = windows_launch_syntax(shell.as_slice());
    #[cfg(windows)]
    if use_mxc_shell {
        return super::super::msys_path::with_launch_shell(shell.as_ref(), || scan(syntax));
    }
    scan(syntax)
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn mock_windows_old_git_with_pwsh() -> impl Drop {
    crate::windows_shell::mxc::test_host::with_old_git_and_pwsh()
}

/// The grammar of the preferred Windows shell. The command can only launch
/// in that shell. Use the PowerShell reader for pwsh and Windows PowerShell;
/// cmd and unsupported POSIX variants do not share either scanner's grammar.
#[cfg(any(windows, test, feature = "test-support"))]
pub(in crate::bash_permissions) fn windows_launch_syntax(
    candidates: &[crate::windows_shell::WindowsShell],
) -> Option<LaunchSyntax> {
    use super::super::executable_case::{program_name, ExecutableNames};
    use crate::windows_shell::WindowsShell;

    let path = match candidates.first()? {
        WindowsShell::Pwsh => return Some(LaunchSyntax::PowerShell { legacy: false }),
        WindowsShell::Powershell => return Some(LaunchSyntax::PowerShell { legacy: true }),
        WindowsShell::Cmd => return None,
        WindowsShell::Posix(path) => path,
    };
    let name = path.file_name()?.to_str()?;
    match program_name(name, ExecutableNames::WINDOWS).as_ref() {
        "bash" => Some(LaunchSyntax::Posix(ShellSyntax::Bash)),
        "sh" | "dash" => Some(LaunchSyntax::Posix(ShellSyntax::Posix)),
        _ => None,
    }
}

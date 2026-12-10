use super::*;
use crate::windows_shell::WindowsShell;

pub(super) fn shell() -> Result<&'static WindowsShell, &'static Support> {
    static SHELL: OnceLock<Result<WindowsShell, Support>> = OnceLock::new();
    SHELL.get_or_init(detect).as_ref()
}

fn detect() -> Result<WindowsShell, Support> {
    let git_bash = which::which("git.exe").ok().and_then(|git| {
        let bash = git.parent()?.parent()?.join("bin").join("bash.exe");
        if !bash.is_file() {
            return None;
        }
        let version = Command::new(git)
            .arg("--version")
            .creation_flags(NO_WINDOW)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let version = version.status.success().then_some(version.stdout)?;
        supported_git(std::str::from_utf8(&version).ok()?).then_some(bash)
    });
    let shells =
        crate::windows_shell::bash_tool_candidates(crate::bash_background::BashShell::Bash);
    let prefer_bash = shells.first().is_some_and(|shell| match shell {
        WindowsShell::Posix(path) => git_bash.as_ref().is_some_and(|git_bash| {
            path.canonicalize()
                .ok()
                .zip(git_bash.canonicalize().ok())
                .is_some_and(|(path, git)| path == git)
        }),
        _ => false,
    });
    if prefer_bash {
        return Ok(WindowsShell::Posix(
            git_bash.expect("checked Git Bash path"),
        ));
    }
    if which::which("pwsh.exe").is_ok() {
        return Ok(WindowsShell::Pwsh);
    }
    if let Some(bash) = git_bash {
        return Ok(WindowsShell::Posix(bash));
    }
    if which::which("powershell.exe").is_ok() {
        return Err(Support::LegacyPowerShellOnly);
    }
    which::which("cmd.exe")
        .map(|_| WindowsShell::Cmd)
        .map_err(|_| Support::ShellMissing)
}

fn supported_git(output: &str) -> bool {
    let Some(version) = output.trim().strip_prefix("git version ") else {
        return false;
    };
    if !version.contains(".windows.") {
        return false;
    }
    let mut parts = version.split('.');
    match (
        parts.next().and_then(|major| major.parse::<u32>().ok()),
        parts.next().and_then(|minor| minor.parse::<u32>().ok()),
    ) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 98),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mxc_shell_git_version_requires_the_git_for_windows_runtime_fix() {
        for version in [
            "git version 2.98.0.rc0.windows.1",
            "git version 2.101.2.windows.1",
            "git version 3.0.0.windows.1",
        ] {
            assert!(super::supported_git(version), "{version}");
        }
        for version in [
            "git version 2.97.42.windows.1",
            "git version 2.98.0",
            "git version unknown.windows.1",
        ] {
            assert!(!super::supported_git(version), "{version}");
        }
    }
}

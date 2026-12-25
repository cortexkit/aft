use super::WindowsShell;
use crate::bash_background::BashShell;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unavailable {
    LegacyPowerShellOnly,
    ShellMissing,
}

#[cfg(windows)]
pub(crate) fn probe_shell() -> Result<WindowsShell, Unavailable> {
    static SHELL: std::sync::Mutex<Option<WindowsShell>> = std::sync::Mutex::new(None);
    let mut found = SHELL.lock().unwrap_or_else(|poison| poison.into_inner());
    if found.is_none() {
        // Not remembered when there is none: the person can install one.
        *found = Some(detect()?);
    }
    Ok(found.clone().expect("set above"))
}

pub(crate) fn shell_for_launch(requested: BashShell) -> Result<WindowsShell, Unavailable> {
    if requested.is_powershell() {
        return Ok(WindowsShell::Pwsh);
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(shell) = test_host::mxc_shell() {
        return Ok(shell);
    }
    #[cfg(windows)]
    return probe_shell();
    #[cfg(not(windows))]
    Err(Unavailable::ShellMissing)
}

#[cfg(windows)]
fn detect() -> Result<WindowsShell, Unavailable> {
    use crate::process_spawn::CommandExt as _;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let git_bash = crate::effective_path::which_installed("git.exe")
        .ok()
        .and_then(|git| {
            let bash = git.parent()?.parent()?.join("bin").join("bash.exe");
            if !bash.is_file() {
                return None;
            }
            let version = Command::new(git)
                .arg("--version")
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output_locked()
                .ok()?;
            let version = version.status.success().then_some(version.stdout)?;
            supported_git(std::str::from_utf8(&version).ok()?).then_some(bash)
        });
    let shells = super::bash_tool_candidates(BashShell::Bash);
    choose_shell(shells.first(), git_bash, |binary| {
        crate::effective_path::which_installed(binary).is_ok()
    })
}

fn choose_shell(
    preferred: Option<&WindowsShell>,
    git_bash: Option<PathBuf>,
    available: impl Fn(&str) -> bool,
) -> Result<WindowsShell, Unavailable> {
    let prefer_bash = preferred.is_some_and(|shell| match shell {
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
    if available("pwsh.exe") {
        return Ok(WindowsShell::Pwsh);
    }
    if let Some(bash) = git_bash {
        return Ok(WindowsShell::Posix(bash));
    }
    if available("powershell.exe") {
        return Err(Unavailable::LegacyPowerShellOnly);
    }
    available("cmd.exe")
        .then_some(WindowsShell::Cmd)
        .ok_or(Unavailable::ShellMissing)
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

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_host {
    use super::*;
    use std::cell::RefCell;

    struct Host {
        preferred: WindowsShell,
        mxc: WindowsShell,
    }

    thread_local! {
        static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    }

    pub(crate) fn preferred_shell() -> Option<WindowsShell> {
        HOST.with_borrow(|host| host.as_ref().map(|host| host.preferred.clone()))
    }

    pub(super) fn mxc_shell() -> Option<WindowsShell> {
        HOST.with_borrow(|host| host.as_ref().map(|host| host.mxc.clone()))
    }

    struct Restore(Option<Host>, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOST.replace(self.0.take());
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn with_cmd_only() -> impl Drop {
        let host = Host {
            preferred: WindowsShell::Cmd,
            mxc: WindowsShell::Cmd,
        };
        Restore(HOST.replace(Some(host)), std::marker::PhantomData)
    }

    pub(crate) fn with_old_git_and_pwsh() -> impl Drop {
        let bash = PathBuf::from("C:/Git/bin/bash.exe");
        let preferred = WindowsShell::Posix(bash.clone());
        let git_bash = supported_git("git version 2.97.0.windows.1").then_some(bash);
        let mxc = choose_shell(Some(&preferred), git_bash, |shell| shell == "pwsh.exe").unwrap();
        Restore(
            HOST.replace(Some(Host { preferred, mxc })),
            std::marker::PhantomData,
        )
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

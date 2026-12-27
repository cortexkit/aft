//! Remembers which shell AFT found.
//!
//! The answer holds until the search path changes, so a shell that the person
//! installs is used without a restart of AFT. One call keeps its shell all the
//! same: a command that was checked in one shell's language must not run in
//! another shell that was installed in between.

use std::cell::RefCell;
use std::ffi::OsString;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Mutex;

use super::WindowsShell;

pub(super) struct Remembered<T>(Mutex<Option<(Vec<OsString>, T)>>);

impl<T: Clone> Remembered<T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// What `find` answered while the search path was the same as now, as long
    /// as `holds` agrees. An error is not remembered.
    pub(super) fn get<E>(
        &self,
        holds: impl FnOnce(&T) -> bool,
        find: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let path = crate::effective_path::installed_search_path();
        let mut known = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some((_, found)) = known
            .as_ref()
            .filter(|(seen, found)| *seen == path && holds(found))
        {
            return Ok(found.clone());
        }
        let found = find()?;
        *known = Some((path, found.clone()));
        Ok(found)
    }
}

/// The shells that the call on this thread has used so far.
#[derive(Default)]
pub(super) struct Call {
    pub(super) usual: Option<Vec<WindowsShell>>,
    pub(super) sandbox: Option<WindowsShell>,
}

thread_local! {
    static CALL: RefCell<Option<Call>> = const { RefCell::new(None) };
}

/// Until it is dropped, this thread keeps each shell that it finds.
pub struct SameShell {
    outermost: bool,
    _this_thread: PhantomData<Rc<()>>,
}

pub fn same_shell_for_call() -> SameShell {
    let outermost = CALL.with_borrow_mut(|call| {
        let outermost = call.is_none();
        call.get_or_insert_default();
        outermost
    });
    SameShell {
        outermost,
        _this_thread: PhantomData,
    }
}

impl Drop for SameShell {
    fn drop(&mut self) {
        if self.outermost {
            CALL.set(None);
        }
    }
}

/// The shell that this thread's call already uses in `place`, else the one that
/// `find` finds.
pub(super) fn for_call<T: Clone, E>(
    place: fn(&mut Call) -> &mut Option<T>,
    find: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let used = CALL.with_borrow_mut(|call| call.as_mut().and_then(|call| place(call).clone()));
    if let Some(shell) = used {
        return Ok(shell);
    }
    let shell = find()?;
    CALL.with_borrow_mut(|call| {
        if let Some(call) = call {
            *place(call) = Some(shell.clone());
        }
    });
    Ok(shell)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::windows_shell::shell_candidates;
    use std::os::unix::fs::PermissionsExt;

    const FOLDER: &str = "AFT_TEST_LATER_SHELL_FOLDER";

    /// Runs in a process of its own, because it changes `PATH`.
    #[test]
    fn a_shell_installed_later_is_used_from_the_next_call_on() {
        let Some(folder) = std::env::var_os(FOLDER).map(std::path::PathBuf::from) else {
            let folder = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg(format!(
                    "{}::a_shell_installed_later_is_used_from_the_next_call_on",
                    module_path!().split_once("::").unwrap().1
                ))
                .env(FOLDER, folder.path())
                .env("PATH", folder.path().join("before"))
                .env_remove("SHELL")
                .env_remove("GIT_INSTALL_ROOT")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let call = same_shell_for_call();
        assert_eq!(shell_candidates(), [WindowsShell::Cmd]);

        // A folder on the search path from the start, and one that comes later.
        let on_path = folder.join("before");
        let installed = folder.join("installed");
        std::fs::create_dir(&on_path).unwrap();
        std::fs::create_dir(&installed).unwrap();
        let install = |shell: std::path::PathBuf| {
            std::fs::write(&shell, "").unwrap();
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
            shell
        };
        install(installed.join("powershell.exe"));
        std::env::set_var(
            "PATH",
            std::env::join_paths([&on_path, &installed]).unwrap(),
        );

        assert_eq!(shell_candidates(), [WindowsShell::Cmd]);
        drop(call);
        let old = [WindowsShell::Powershell, WindowsShell::Cmd];
        assert_eq!(shell_candidates(), old);
        install(on_path.join("pwsh.exe"));
        assert_eq!(shell_candidates()[0], WindowsShell::Pwsh);
    }
}

//! Who caused a language server's start, and how the server may run.
//!
//! A language server runs code from the project: build scripts, plugins, or a
//! server program inside the project's own folder. The caller of a tool can
//! have written that code, so a server must not get more rights than the
//! caller has. Every start is decided in one place
//! (`LspManager::admit_file_server_start`), which reads the caller from here.
//!
//! The caller travels as a thread scope, like the route of a permission
//! question. Work that can start a server on another thread must take
//! [`current`] with it and [`enter`] it there.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// What agents read when their session may not cause a server's start.
pub const NOT_FOR_THIS_CALLER_REASON: &str =
    "AFT doesn't start language servers for connected apps or other computers";

/// What agents read when AFT lost track of who made the call.
pub(crate) const UNKNOWN_CALLER_REASON: &str =
    "AFT couldn't tell which session asked for this language server, so it didn't start it";

/// The caller that a language server would start for.
#[derive(Clone)]
pub enum ServerStart {
    /// The person's own session: the server is an ordinary process.
    Person,
    /// The caller never causes a start and gets no running server either,
    /// because asking it means opening files in it.
    Refused,
    /// A worker: the server runs inside the worker's own sandbox.
    Confined(Arc<dyn ServerSandbox>),
}

/// The sandbox of one worker, as far as language servers need it.
pub trait ServerSandbox: Send + Sync {
    /// The folder whose programs must not run for this worker. `Some` only
    /// where the sandbox can't hold a language server (Windows), so that the
    /// worker at least can't bring the program itself.
    fn excluded_programs(&self) -> Option<PathBuf>;

    /// Put `launch` into the sandbox. `None` when the person has switched the
    /// worker's sandbox off or this computer has none, so the program starts
    /// as an ordinary process. An error means that it must not start at all.
    fn confine(&self, launch: &ServerLaunch<'_>) -> Result<Option<ConfinedLaunch>, String>;
}

/// A program that AFT runs for a language server: the server itself, or a
/// lookup that belongs to its start.
pub struct ServerLaunch<'a> {
    pub program: &'a OsStr,
    pub args: &'a [String],
    pub env: &'a HashMap<String, String>,
    /// Folders the program reads besides the project, such as the servers
    /// that AFT installed.
    pub reads: &'a [PathBuf],
}

/// A command that is ready to start inside the sandbox. The caller adds only
/// the working directory, the pipes and the process group.
pub struct ConfinedLaunch {
    pub command: Command,
    /// Owns the private folders of the launch. Keep it until the program and
    /// everything it started have ended.
    pub lease: Box<dyn Send + Sync>,
}

thread_local! {
    static CURRENT: RefCell<Option<ServerStart>> = const { RefCell::new(None) };
}

/// Restores the caller that was named before [`enter`].
pub struct ServerStartScope(Option<ServerStart>);

impl Drop for ServerStartScope {
    fn drop(&mut self) {
        CURRENT.with(|slot| slot.replace(self.0.take()));
    }
}

/// Name the caller for the language-server work of this thread.
#[must_use]
pub fn enter(start: Option<ServerStart>) -> ServerStartScope {
    ServerStartScope(CURRENT.with(|slot| slot.replace(start)))
}

/// The caller named on this thread. Edits that arrive from another computer
/// are refused whatever the thread says.
pub fn current() -> Option<ServerStart> {
    if aft_db::read_fence::remote_mutation() {
        return Some(ServerStart::Refused);
    }
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Whether the caller on this thread may only read diagnostics that are
/// already stored.
pub fn refused() -> bool {
    matches!(current(), Some(ServerStart::Refused))
}

/// The sandbox of the worker that made this call.
pub(crate) fn confined() -> Option<Arc<dyn ServerSandbox>> {
    match current() {
        Some(ServerStart::Confined(sandbox)) => Some(sandbox),
        _ => None,
    }
}

/// Put a lookup that belongs to a server into the sandbox its server has.
/// `None` means that it runs as an ordinary process.
pub(crate) fn confined_lookup(
    sandbox: Option<&dyn ServerSandbox>,
    program: &OsStr,
    args: &[String],
    env: &HashMap<String, String>,
) -> Result<Option<ConfinedLaunch>, String> {
    let Some(sandbox) = sandbox else {
        return Ok(None);
    };
    sandbox.confine(&ServerLaunch {
        program,
        args,
        env,
        reads: &[],
    })
}

impl std::fmt::Debug for ServerStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Person => "Person",
            Self::Refused => "Refused",
            Self::Confined(_) => "Confined",
        })
    }
}

/// Which of two callers a queued change starts a server for. The person's own
/// call would start one anyway, and a worker's stays in its sandbox.
pub(crate) fn stronger(
    left: Option<ServerStart>,
    right: Option<ServerStart>,
) -> Option<ServerStart> {
    let rank = |start: &Option<ServerStart>| match start {
        Some(ServerStart::Person) => 3,
        Some(ServerStart::Confined(_)) => 2,
        Some(ServerStart::Refused) => 1,
        None => 0,
    };
    if rank(&right) > rank(&left) {
        right
    } else {
        left
    }
}

/// Whether `path`, or the file that its links lead to, lies in `folder`.
pub fn lies_in(path: &Path, folder: &Path) -> bool {
    use crate::path_identity::canonicalize_normalized;
    // The name's own folder is resolved separately: a link that leads out of
    // the project is still a file that the project chooses.
    let by_name = path
        .parent()
        .map(canonicalize_normalized)
        .is_some_and(|parent| parent.starts_with(folder));
    by_name || canonicalize_normalized(path).starts_with(folder)
}

/// Why a program inside the worker's checkout was not used.
pub(crate) fn program_in_checkout_reason(name: &str, path: &Path) -> String {
    format!(
        "AFT didn't start {name} for this worker, {CHECKOUT_REASON}{}",
        path.display()
    )
}

const SANDBOX_REASON: &str = "inside the worker's sandbox: ";
const CHECKOUT_REASON: &str = "because the only one it found is inside the checkout: ";

/// Why a server could not start under the worker's sandbox.
pub(crate) fn sandbox_reason(name: &str, cause: &str) -> String {
    format!("AFT couldn't start {name} {SANDBOX_REASON}{cause}")
}

/// A gap that comes from the caller's rights, in the words of `inspect`'s text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RightsGap {
    pub text: &'static str,
    /// Whether the same call can succeed later.
    pub retryable: bool,
}

/// Recognize the reason of a start that the caller's rights prevented.
pub fn rights_gap(reason: &str) -> Option<RightsGap> {
    let (text, retryable) = if reason.contains(NOT_FOR_THIS_CALLER_REASON) {
        (NOT_FOR_THIS_CALLER_REASON, false)
    } else if reason.contains(UNKNOWN_CALLER_REASON) {
        (UNKNOWN_CALLER_REASON, false)
    } else if reason.contains(CHECKOUT_REASON) {
        (
            "the only checker found is inside the checkout, and AFT doesn't run it from there for a worker",
            false,
        )
    } else if reason.contains(SANDBOX_REASON) {
        (
            "the checker couldn't start inside the worker's sandbox",
            true,
        )
    } else {
        return None;
    };
    Some(RightsGap { text, retryable })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_ends_with_its_guard_and_does_not_reach_other_threads() {
        assert!(current().is_none());
        {
            let _outer = enter(Some(ServerStart::Person));
            {
                let _inner = enter(Some(ServerStart::Refused));
                assert!(refused());
                std::thread::spawn(|| assert!(current().is_none()))
                    .join()
                    .unwrap();
            }
            assert!(matches!(current(), Some(ServerStart::Person)));
        }
        assert!(current().is_none());
    }

    #[test]
    fn a_queued_start_belongs_to_the_caller_who_may_do_more() {
        let person = || Some(ServerStart::Person);
        let refused = || Some(ServerStart::Refused);
        assert!(matches!(
            stronger(refused(), person()),
            Some(ServerStart::Person)
        ));
        assert!(matches!(
            stronger(person(), refused()),
            Some(ServerStart::Person)
        ));
        assert!(matches!(
            stronger(None, refused()),
            Some(ServerStart::Refused)
        ));
    }

    #[test]
    fn a_program_in_the_checkout_counts_by_name_and_by_real_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::path_identity::canonicalize_normalized(dir.path());
        let checkout = base.join("checkout");
        let outside = base.join("outside");
        std::fs::create_dir_all(checkout.join("node_modules/.bin")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let local = checkout.join("node_modules/.bin/server");
        std::fs::write(&local, "").unwrap();
        std::fs::write(outside.join("server"), "").unwrap();
        assert!(lies_in(&local, &checkout));
        assert!(!lies_in(&outside.join("server"), &checkout));
        #[cfg(unix)]
        {
            let into = outside.join("link");
            std::os::unix::fs::symlink(&local, &into).unwrap();
            assert!(lies_in(&into, &checkout), "a link into the checkout");
            let out = checkout.join("out");
            std::os::unix::fs::symlink(outside.join("server"), &out).unwrap();
            assert!(lies_in(&out, &checkout), "a link that the checkout holds");
        }
    }
}

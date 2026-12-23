use std::ffi::OsStr;
use std::path::Path;

pub const SHIMS_DIR_NAME: &str = "shims";
pub const GH_SHIMS_DIR_ENV: &str = "AFT_GH_SHIMS_DIR";
pub const GH_SHIM_BINARY_ENV: &str = "AFT_GH_SHIM_BINARY";

/// Environment variable that carries the ticket into a spawned command.
pub const GH_SHIM_TICKET_ENV: &str = "AFT_GH_SHIM_TICKET";
/// Restriction hint added only by worker launch planning. It cannot grant identity.
/// `ck motor` reads it too, to keep a command for main agents out of worker
/// shells, so the name and the value `1` must stay.
pub const GH_SHIM_WORKER_ENV: &str = "AFT_GH_SHIM_WORKER";
/// Set to `1` by the daemon exactly when its resolved configuration (which
/// honours `harnesses.<name>.github.shim`) put the shim on a child's `PATH`.
/// The shim treats only `1` as meaningful: the child's shell can set any
/// variable, so no value of this variable may switch governance off.
pub const GH_SHIM_ENABLED_ENV: &str = "AFT_GH_SHIM_ENABLED";
/// The program that a shell on Windows runs as `gh`: AFT's own executable under
/// this name. A script can't do this, because `cmd.exe` reads a script's
/// arguments a second time and changes quotes, `%`, `^`, `&` and line breaks.
pub const WINDOWS_GH_EXE: &str = "gh.exe";

/// A file with this name beside [`WINDOWS_GH_EXE`] makes that program refuse
/// every command.
pub const WINDOWS_GH_REFUSES: &str = "gh.refuses";

/// What `gh` says while AFT has no program that it could verify.
pub const GH_SHIM_VERIFICATION_REFUSAL: &str = "gh: AFT could not verify its GitHub shim for this shell, so this command was not run. Run it again; if it keeps failing, AFT's log names the reason.";

/// Whether the running program is a `gh.exe` that was put there to refuse.
pub fn refuses_every_command() -> bool {
    cfg!(windows)
        && std::env::current_exe().is_ok_and(|path| {
            is_gh_entry(path.as_os_str())
                && path
                    .with_file_name(WINDOWS_GH_REFUSES)
                    .symlink_metadata()
                    .is_ok()
        })
}

/// Whether a program was started as `gh`, the entry that AFT puts on the `PATH`
/// of an agent's shell, and not as `aft`.
pub fn is_gh_entry(program: &OsStr) -> bool {
    is_gh_name(program, cfg!(windows))
}

fn is_gh_name(program: &OsStr, windows: bool) -> bool {
    let Some(name) = Path::new(program).file_name() else {
        return false;
    };
    // Windows ignores case in file names, and a shell may leave `.exe` out.
    name == "gh"
        || (windows
            && (name.eq_ignore_ascii_case("gh") || name.eq_ignore_ascii_case(WINDOWS_GH_EXE)))
}

/// [`is_gh_entry`] for the running program. On Windows the caller chooses the
/// first argument freely, so the name of the executable file counts too.
pub fn started_as_gh(first_argument: Option<&OsStr>) -> bool {
    first_argument.is_some_and(is_gh_entry)
        || (cfg!(windows)
            && std::env::current_exe().is_ok_and(|path| is_gh_entry(path.as_os_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_is_recognised_by_its_file_name() {
        for name in ["gh", "/shims/gh"] {
            assert!(is_gh_name(OsStr::new(name), false), "{name}");
            assert!(is_gh_name(OsStr::new(name), true), "{name}");
        }
        for name in ["gh.exe", "GH", "Gh.EXE", "/shims/gh.exe"] {
            assert!(!is_gh_name(OsStr::new(name), false), "{name}");
            assert!(is_gh_name(OsStr::new(name), true), "{name}");
        }
        for name in ["", "aft", "aft.exe", "gh-dash.exe", "gh.cmd", "ghq"] {
            assert!(!is_gh_name(OsStr::new(name), true), "{name}");
        }
    }
}

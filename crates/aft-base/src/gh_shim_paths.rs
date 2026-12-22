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
pub const WINDOWS_GH_CMD_PREFIX: &str =
    "@echo off\r\nsetlocal\r\nset \"AFT_GH_SHIM_ENABLED=1\"\r\n\"";

/// Render the Windows command wrapper separately so its quoting contract can be
/// checked on every development platform; `cmd.exe` dispatch still requires
/// the native Windows CI oracle.
pub fn windows_gh_cmd(binary: &Path) -> Vec<u8> {
    let rendered = binary.to_string_lossy();
    debug_assert!(!rendered.contains('"'));
    let rendered = rendered.replace('%', "%%");
    format!("{WINDOWS_GH_CMD_PREFIX}{rendered}\" gh-shim %*\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_wrapper_uses_the_explicit_gh_shim_dispatch_form() {
        assert_eq!(
            String::from_utf8(windows_gh_cmd(Path::new(r"C:\AFT Dev\aft.exe"))).unwrap(),
            "@echo off\r\nsetlocal\r\nset \"AFT_GH_SHIM_ENABLED=1\"\r\n\"C:\\AFT Dev\\aft.exe\" gh-shim %*\r\n"
        );
    }
}

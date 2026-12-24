//! Every sentence that names the list a command is missing from. The signed
//! list's wording must stay unchanged while that list decides.

use super::super::manifest_guard::undeclared_subject;
use super::super::*;

/// The built-in list, as a refusal names it. Its commands are declared for macOS,
/// Linux and Windows, so elsewhere even a listed command is refused.
const LIST: &str = if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
    "AFT's list of GitHub commands for bots"
} else {
    "AFT's list of GitHub commands for bots on this system"
};

/// The refusal of a command that no list names, or not for this system.
pub(in crate::gh_shim) fn undeclared(args: &[OsString], manifest: &Manifest) -> String {
    undeclared_in(args, manifest.is_built_in(), manifest.manifest_version)
}

/// [`undeclared`] for a caller that no longer has the list itself.
/// `manifest_version` is the version of a signed list.
pub(in crate::gh_shim) fn undeclared_in(
    args: &[OsString],
    built_in: bool,
    manifest_version: u64,
) -> String {
    if !built_in {
        return unclassified_refusal_text(args, manifest_version);
    }
    format!(
        "{} is not in {LIST} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to commands that are not in the list",
        undeclared_subject(args)
    )
}

/// The refusal of a read that the shim answers only from a list.
pub(in crate::gh_shim) fn undeclared_read(command: &str, manifest: &Manifest) -> String {
    if manifest.is_built_in() {
        return format!("read verb \"{command}\" is not in {LIST}");
    }
    format!(
        "read verb \"{command}\" is not declared in manifest {}; ask the operator to update the manifest.",
        manifest.manifest_version
    )
}

/// The refusal of an operation that is described instead of quoted.
pub(in crate::gh_shim) fn undeclared_operation(operation: &str, manifest: &Manifest) -> String {
    if manifest.is_built_in() {
        format!("{operation} is not in {LIST}")
    } else {
        format!("{operation} is not declared in the signed manifest")
    }
}

/// The same for a bot write from a shell that carries a ticket.
pub(in crate::gh_shim) fn undeclared_bot_write(built_in: bool) -> String {
    if built_in {
        format!("this GitHub command is not in {LIST} (not_governed).")
    } else {
        "this GitHub command is not declared in the signed manifest (not_governed); ask the operator to update the manifest and start the command again.".to_string()
    }
}

/// The refusal of a command that only the person can run, in one shape.
pub(in crate::gh_shim) fn no_bot_route(tuple: &str, row_text: &str, manifest: &Manifest) -> String {
    let list = if manifest.is_built_in() {
        String::new()
    } else {
        format!(" in manifest {}", manifest.manifest_version)
    };
    format!("verb \"{tuple}\" has no bot-speech route{list}; {row_text}")
}

/// The line of `gh auth status` for the built-in list.
pub(in crate::gh_shim) const AUTH_STATUS_LINE: &str =
    concat!("Command list: built into AFT ", env!("CARGO_PKG_VERSION"));

/// The state that `gh --status` reports for the built-in list.
pub(in crate::gh_shim) const STATUS_STATE: &str = "built_in";

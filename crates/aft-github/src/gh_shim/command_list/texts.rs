//! Every sentence that names the list a command is missing from, or that there is
//! no list.

use super::super::api_rules::{api_args, Invocation};
use super::super::manifest_guard::undeclared_subject;
use super::super::*;

/// The built-in list, as a refusal names it. Its commands are declared for macOS,
/// Linux and Windows, so elsewhere even a listed command is refused.
const LIST: &str = if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
    "AFT's list of GitHub commands for bots"
} else {
    "AFT's list of GitHub commands for bots on this system"
};

/// What helps while nobody says which repositories have a bot. It is one text
/// for a Service Connections that isn't there, is too old, or didn't answer yet.
macro_rules! no_list {
    ($refused:literal) => {
        concat!(
            $refused,
            " is refused because Service Connections hasn't said which repositories have a GitHub bot. Nothing was sent. Start the command again. If it repeats, ask the person to check that Service Connections is installed and running, or to turn off `github.shim`."
        )
    };
}

/// The refusals while no list is in force.
pub(in crate::gh_shim) const NO_LIST: &str = concat!(
    no_list!("This GitHub write"),
    " Otherwise the write could go out under the person's own GitHub login where a bot should write. Reads still work."
);
pub(in crate::gh_shim) const NO_LIST_FOR_CACHE_DELETE: &str = no_list!("`gh cache delete`");
pub(in crate::gh_shim) const NO_LIST_FOR_SECRET_LIST: &str = no_list!("`gh secret list`");
pub(in crate::gh_shim) const NO_LIST_FOR_VARIABLES: &str = no_list!("This `gh variable` command");
pub(in crate::gh_shim) const NO_LIST_FOR_ENVIRONMENTS: &str =
    no_list!("Changing a deployment environment");
pub(in crate::gh_shim) const NO_LIST_FOR_SECURITY_REPORTS: &str =
    no_list!("Reading or changing a private security report");
pub(in crate::gh_shim) const NO_LIST_FOR_COMMENT_DELETE: &str = no_list!("Deleting a comment");
pub(in crate::gh_shim) const NO_LIST_FOR_RUN_APPROVAL: &str = no_list!("the approval");

/// The refusal of a command that no list names, or not for this system.
pub(in crate::gh_shim) fn undeclared(args: &[OsString]) -> String {
    format!(
        "{} is not in {LIST} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to commands that are not in the list",
        undeclared_subject(args)
    )
}

/// The refusal of a read that the shim answers only from the list.
pub(in crate::gh_shim) fn undeclared_read(command: &str) -> String {
    format!("read verb \"{command}\" is not in {LIST}")
}

/// The refusal of an operation that is described instead of quoted.
pub(in crate::gh_shim) fn undeclared_operation(operation: &str) -> String {
    format!("{operation} is not in {LIST}")
}

/// The same for a bot write from a shell that carries a ticket.
pub(in crate::gh_shim) fn undeclared_bot_write(args: &[OsString]) -> String {
    let mut text = format!("this GitHub command is not in {LIST} (not_governed).");
    if let Some((repository, number)) = raw_new_comment(args) {
        text.push_str(&format!(
            " To comment, use `gh issue comment {number} -R {repository} --body-file FILE`."
        ));
    }
    text
}

/// The repository and the number of a new comment that is written through
/// `gh api`, which has its own command in the list.
fn raw_new_comment(args: &[OsString]) -> Option<(String, u64)> {
    let request = Invocation::parse(api_args(args)?)?;
    if request.effective_method() != "POST" {
        return None;
    }
    let path = request.endpoint.trim_start_matches('/');
    let ["repos", owner, name, "issues", number, "comments"] =
        path.split('/').collect::<Vec<_>>()[..]
    else {
        return None;
    };
    // Both go into a command that the reader may copy.
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    (plain(owner) && plain(name))
        .then(|| Some((format!("{owner}/{name}"), number.parse().ok()?)))
        .flatten()
}

/// The refusal of a command that only the person can run, in one shape.
pub(in crate::gh_shim) fn no_bot_route(tuple: &str, row_text: &str) -> String {
    format!("verb \"{tuple}\" has no bot-speech route; {row_text}")
}

/// The line of `gh auth status` for the list.
pub(in crate::gh_shim) const AUTH_STATUS_LINE: &str =
    concat!("Command list: built into AFT ", env!("CARGO_PKG_VERSION"));

/// The state that `gh --status` reports while the list is in force.
pub(in crate::gh_shim) const STATUS_STATE: &str = "built_in";

/// The same while Service Connections doesn't decide, so no list is in force.
pub(in crate::gh_shim) const STATUS_NO_LIST: &str = "none";

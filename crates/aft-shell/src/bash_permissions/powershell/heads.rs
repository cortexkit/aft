//! What a command's head word names: a listed cmdlet, a location function,
//! another PowerShell command, or a native program.

use super::{
    aliases,
    cmdlets::{self, Cmdlet},
    paths,
    policy::basename,
};

pub(super) enum Head {
    Cmdlet(&'static Cmdlet),
    /// `cd..`, `cd\`, `cd~` or a drive function such as `D:`.
    Location,
    /// A cmdlet, function or alias that is not on the list.
    PowerShell,
    Native,
}

/// Whether PowerShell looks the head up as a command name. A head with a
/// path separator names a file instead (the `cd\` function excepted).
pub(super) fn bare(head: &str) -> bool {
    !head.contains(['/', '\\']) || head.eq_ignore_ascii_case("cd\\")
}

/// The name the reader uses for permission patterns and the path model:
/// the aliased cmdlet for a bare name, the file name for a path.
pub(super) fn canonical(head: &str, legacy: bool) -> &str {
    if bare(head) {
        aliases::canonical(head, legacy)
    } else {
        basename(head)
    }
}

/// PowerShell reads `module\command` as a command from a module, and when
/// the head does not resolve as a file it imports the module first, which
/// runs the module's code. The module part ends at the first backslash
/// unless a colon (a drive) comes earlier. A leading `.\`, `..\` or `\`
/// names a relative or rooted path, which is how agents run project files.
pub(super) fn module_qualified(head: &str) -> bool {
    if head.eq_ignore_ascii_case("cd\\") {
        return false;
    }
    match head.find(['\\', ':']) {
        Some(index) if head.as_bytes()[index] == b'\\' => {
            !matches!(&head[..index], "" | "." | "..")
        }
        _ => false,
    }
}

pub(super) fn classify(head: &str, canonical: &str, legacy: bool) -> Head {
    if !bare(head) {
        return Head::Native;
    }
    if paths::location_function(canonical) {
        return Head::Location;
    }
    if let Some(cmdlet) = cmdlets::lookup(canonical, legacy) {
        return Head::Cmdlet(cmdlet);
    }
    if names_powershell_command(canonical, legacy) {
        Head::PowerShell
    } else {
        Head::Native
    }
}

// Functions in a default session that are not in the alias table and do not
// have a verb-noun name (InitialSessionState.BuiltInFunctions in pwsh 7.5.2,
// plus `more` and `ImportSystemModules` from Windows PowerShell 5.1).
const DEFAULT_FUNCTIONS: &[&str] = &[
    "help",
    "prompt",
    "TabExpansion2",
    "oss",
    "Pause",
    "more",
    "ImportSystemModules",
];

// `Get-Verb` in pwsh 7.5.2, plus `Ping` from Windows PowerShell 5.1. Every
// built-in cmdlet and every module command that follows PowerShell's naming
// rules uses one of these verbs.
const VERBS: &[&str] = &[
    "Add",
    "Approve",
    "Assert",
    "Backup",
    "Block",
    "Build",
    "Checkpoint",
    "Clear",
    "Close",
    "Compare",
    "Complete",
    "Compress",
    "Confirm",
    "Connect",
    "Convert",
    "ConvertFrom",
    "ConvertTo",
    "Copy",
    "Debug",
    "Deny",
    "Deploy",
    "Disable",
    "Disconnect",
    "Dismount",
    "Edit",
    "Enable",
    "Enter",
    "Exit",
    "Expand",
    "Export",
    "Find",
    "Format",
    "Get",
    "Grant",
    "Group",
    "Hide",
    "Import",
    "Initialize",
    "Install",
    "Invoke",
    "Join",
    "Limit",
    "Lock",
    "Measure",
    "Merge",
    "Mount",
    "Move",
    "New",
    "Open",
    "Optimize",
    "Out",
    "Ping",
    "Pop",
    "Protect",
    "Publish",
    "Push",
    "Read",
    "Receive",
    "Redo",
    "Register",
    "Remove",
    "Rename",
    "Repair",
    "Request",
    "Reset",
    "Resize",
    "Resolve",
    "Restart",
    "Restore",
    "Resume",
    "Revoke",
    "Save",
    "Search",
    "Select",
    "Send",
    "Set",
    "Show",
    "Skip",
    "Split",
    "Start",
    "Step",
    "Stop",
    "Submit",
    "Suspend",
    "Switch",
    "Sync",
    "Test",
    "Trace",
    "Unblock",
    "Undo",
    "Uninstall",
    "Unlock",
    "Unprotect",
    "Unpublish",
    "Unregister",
    "Update",
    "Use",
    "Wait",
    "Watch",
    "Write",
];

#[cfg(test)]
pub(super) fn approved_verbs() -> &'static [&'static str] {
    VERBS
}

/// Whether a bare name resolves to a PowerShell command rather than a
/// program. PowerShell looks up aliases, functions and cmdlets before
/// programs, and autoloads module commands by name, so a verb-noun name is
/// treated as a PowerShell command even when the reader does not know it.
fn names_powershell_command(name: &str, legacy: bool) -> bool {
    if aliases::known(name, legacy)
        || DEFAULT_FUNCTIONS
            .iter()
            .any(|function| function.eq_ignore_ascii_case(name))
    {
        return true;
    }
    match name.split_once('-') {
        Some((verb, noun)) => {
            !noun.is_empty()
                && !name.contains('.')
                && VERBS.iter().any(|known| known.eq_ignore_ascii_case(verb))
        }
        None => false,
    }
}

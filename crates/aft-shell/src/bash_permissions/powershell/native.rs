use super::{
    policy::{is_static_word, program},
    Command,
};
use crate::bash_permissions::{executable_case::ExecutableNames, indirect};

/// Whether a native program's arguments are outside what the reader models.
pub(super) fn unreadable(command: &Command) -> bool {
    let head = &command.words[0];
    let name = program(head);
    // The PowerShell policy handles nested literal blocks in these shells.
    if matches!(name.as_str(), "pwsh" | "powershell") {
        return false;
    }

    let args = &command.words[1..];
    let mut words = args.iter().zip(&command.raw_words[1..]);
    if words.any(|(arg, raw)| !is_static_word(raw) || may_change(arg, raw)) {
        return true;
    }
    if batch_file_risk(head, args) {
        return true;
    }

    let delegation = indirect::inspect_argv(&name, args, ExecutableNames::WINDOWS);
    // Bash's launcher models emit shell source, not a structured child argv.
    // Re-parsing that source would not model how a Windows child is launched.
    delegation.unreadable
        || !delegation.scripts.is_empty()
        || !delegation.code_files.is_empty()
        || !delegation.write_dirs.is_empty()
}

/// Whether a native program can get the literal argument `arg`, written as
/// `raw`, in another form or not at all.
pub(super) fn may_change(arg: &str, raw: &str) -> bool {
    // Expansions can change argv, and legacy argument passing can remove an
    // empty argument even on modern PowerShell when it launches a batch file.
    // Embedded quotes also survive lexical parsing but not Windows PowerShell
    // 5.1's native command-line reconstruction; pwsh's behavior depends on its
    // argument-passing mode, which this reader does not model. In 5.1, whitespace
    // makes PowerShell quote an argument, and a trailing backslash then escapes
    // that closing quote. Check both editions because pwsh still uses legacy
    // argument passing for batch files.
    arg.is_empty()
        || arg.contains('"')
        || (arg.ends_with('\\') && arg.chars().any(char::is_whitespace))
        || raw.starts_with('@')
        || splits_parameter_token(raw)
}

/// PowerShell ends an unquoted `-name.rest`, `-name[0]` or `-name,value`
/// native parameter after `-name` (pwsh 7.5.2 passes `-Dmaven.test=true` as
/// `-Dmaven` and `.test=true`), so the argv in the pattern would be wrong.
/// En dash, em dash and horizontal bar are parameter prefixes too, and the
/// character after any prefix can be a Unicode letter.
fn splits_parameter_token(raw: &str) -> bool {
    let mut chars = raw.chars();
    chars
        .next()
        .is_some_and(|dash| matches!(dash, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}'))
        && chars
            .next()
            .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '?'))
        && raw
            .split(':')
            .next()
            .is_some_and(|name| name.contains(['.', '[', ',']))
}

/// Windows runs a `.bat` or `.cmd` file through cmd.exe, which parses the
/// whole command line again: `&`, `|`, `<`, `>`, `^`, `%` and `!` act as
/// separators, redirections and expansions, and PowerShell's legacy argument
/// passing for batch files leaves them unquoted. An explicit batch extension
/// is always unreadable. A name without a known extension may resolve to a
/// batch file through PATHEXT, so it is unreadable when an argument contains
/// one of those characters, a double quote or a line break.
fn batch_file_risk(head: &str, args: &[String]) -> bool {
    let name = super::policy::basename(head)
        .trim_end_matches([' ', '.'])
        .to_ascii_lowercase();
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("bat" | "cmd") => true,
        Some(
            "exe" | "com" | "ps1" | "vbs" | "vbe" | "js" | "jse" | "wsf" | "wsh" | "msc" | "cpl",
        ) => false,
        _ => args
            .iter()
            .any(|arg| arg.contains(['&', '|', '<', '>', '^', '%', '!', '"', '\r', '\n'])),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn review_six_unicode_parameter_prefixes_split() {
        for raw in ["-é[0]", "-λ,value", "–p[0]", "—p,rest", "―p.value"] {
            assert!(super::splits_parameter_token(raw), "{raw:?}");
        }
        for raw in ["-1[0]", "-p:[0]", "'-p[0]'", "–1[0]"] {
            assert!(!super::splits_parameter_token(raw), "{raw:?}");
        }
    }
}

/// Windows programs that start another program named in their arguments,
/// schedule one, or run script code. `name` is the lowercase program name
/// without its extension.
pub(super) fn windows_launcher(name: &str) -> bool {
    matches!(
        name,
        "forfiles"
            | "wmic"
            | "schtasks"
            | "at"
            | "rundll32"
            | "pcalua"
            | "runas"
            | "wt"
            | "mshta"
            | "cscript"
            | "wscript"
            | "msiexec"
            | "regsvr32"
            | "bitsadmin"
            | "explorer"
            | "sc"
            | "git-bash"
            | "mintty"
            | "wslg"
            | "debian"
            | "kali"
            | "alpine"
            | "arch"
    ) || ["ubuntu", "opensuse", "sles", "fedora", "oraclelinux"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

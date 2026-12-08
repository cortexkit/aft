use super::{
    aliases, paths,
    policy::{basename, is_static_word, program},
    Command,
};
use crate::bash_permissions::{executable_case::ExecutableNames, indirect};

pub(super) fn unreadable(command: &Command, canonical: &str, legacy: bool) -> bool {
    let head = &command.words[0];
    if is_powershell_command(head, canonical, legacy) {
        return false;
    }

    let args = &command.words[1..];
    // Expansions can change argv, and legacy argument passing can remove an
    // empty argument even on modern PowerShell when it launches a batch file.
    if args
        .iter()
        .zip(&command.raw_words[1..])
        .any(|(arg, raw)| arg.is_empty() || !is_static_word(raw) || raw.starts_with('@'))
    {
        return true;
    }

    let delegation = indirect::inspect_argv(&program(head), args, ExecutableNames::WINDOWS);
    // Bash's launcher models emit shell source, not a structured child argv.
    // Re-parsing that source would not model how a Windows child is launched.
    delegation.unreadable
        || !delegation.scripts.is_empty()
        || !delegation.code_files.is_empty()
        || !delegation.write_dirs.is_empty()
}

fn is_powershell_command(head: &str, canonical: &str, legacy: bool) -> bool {
    // The PowerShell policy handles nested literal blocks in these shells.
    if matches!(program(head).as_str(), "pwsh" | "powershell") {
        return true;
    }
    let name = basename(head);
    if head != name || name.contains(['.', ':']) {
        return false;
    }
    // A hyphenated name alone is not evidence that the head is a cmdlet.
    aliases::alternates(canonical, legacy).next().is_some()
        || paths::has_command_model(canonical)
        || canonical.eq_ignore_ascii_case("Start-ThreadJob")
}

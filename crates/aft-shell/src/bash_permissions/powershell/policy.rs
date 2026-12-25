use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use super::{
    aliases, argv, cmdlets,
    heads::{self, Head},
    native, paths, scan_with_effects, Command, Opaque,
};
use crate::access_policy::AccessOperation;
use crate::bash_permissions::{
    arity,
    git_subcommand::GitCommand,
    scan::{
        escape_arguments, parse_failed_ask, push_ask, push_external_path, resolve_on_disk,
        ReadExemption, READ_ONLY_FILE_COMMANDS,
    },
    scan_report::{self, Reason},
    PermissionAsk, PermissionKind,
};

/// Give a report the commands of a line without looking up any path.
pub(in crate::bash_permissions) fn report_commands(source: &str) {
    if let Ok(scan) = scan_with_effects(source) {
        report_scanned(&scan);
    }
}

fn report_scanned(scan: &super::Scan) {
    scan_report::commands(scan.commands.iter().map(|command| scan_report::Command {
        text: command.resource.clone(),
        argv: argv::of(command),
    }));
}

pub(in crate::bash_permissions) fn permission_asks(
    source: &str,
    project_root: &Path,
    cwd: &Path,
    legacy: bool,
    read_exemption: Option<ReadExemption<'_>>,
) -> Vec<PermissionAsk> {
    let scan = match scan_with_effects(source) {
        Ok(scan) => scan,
        Err(opaque) => {
            let reason = match opaque {
                Opaque::DynamicCommandName => Reason::Dynamic,
                _ => Reason::UnsupportedSyntax,
            };
            scan_report::note(reason, None);
            return vec![parse_failed_ask(true)];
        }
    };
    report_scanned(&scan);
    if escape_arguments::active() {
        super::escape_arguments::collect(&scan, cwd, Some(project_root), legacy);
    }
    if scan.unreadable_effects {
        return vec![parse_failed_ask(true)];
    }
    let Some(commands) = scan
        .commands
        .into_iter()
        .map(super::ScannedCommand::into_text)
        .collect::<Option<Vec<_>>>()
    else {
        scan_report::note(Reason::UnsupportedSyntax, None);
        return vec![parse_failed_ask(true)];
    };
    if commands.is_empty() {
        return if source.trim().is_empty() {
            Vec::new()
        } else {
            vec![parse_failed_ask(false)]
        };
    }
    let root = resolve_on_disk(project_root);
    let cwd = resolve_on_disk(cwd);
    let names: Vec<_> = commands
        .iter()
        .map(|command| {
            let head = &command.words[0];
            // Only a name PowerShell looks up can select a cmdlet's path model;
            // a path-qualified head runs a file whatever its name is.
            let canonical = heads::canonical(head, legacy);
            (canonical, if heads::bare(head) { canonical } else { "" })
        })
        .collect();
    let directory_changes = names
        .iter()
        .filter(|(_, model)| paths::changes_directory(model))
        .count();
    let mut asks = Vec::new();
    let mut seen = HashSet::new();
    for (command, (canonical, model)) in commands.iter().zip(names) {
        scan_report::checkpoint();
        let unreadable = || {
            scan_report::note(
                unreadable_reason(command, canonical),
                Some(&command.resource),
            );
            vec![parse_failed_ask(true)]
        };
        // A transfer can put a link at or below its destination. The reader
        // sees only the old filesystem and flattens nested commands, so it
        // cannot trust other path lookups in the same line.
        if paths::can_relocate_links(model)
            && (commands.len() > 1
                || command
                    .redirects
                    .iter()
                    .any(|redirect| !redirect.raw.eq_ignore_ascii_case("$null")))
        {
            return unreadable();
        }
        let literal_block = command.invocation && is_block(&command.raw_words[0]);
        if command.method
            || if literal_block {
                // Block arguments can become command arguments inside the body.
                command.words.len() != 1
            } else {
                unknown_head(command)
            }
        {
            return unreadable();
        }
        // Nested commands are reported with their enclosing command, not in
        // execution order. A directory change can invalidate relative paths
        // anywhere else in the line, including in an argument substitution.
        let path_cwd = (directory_changes == 0
            || (directory_changes == 1 && paths::changes_directory(model)))
        .then_some(cwd.as_path());
        let redirect_cwd = (directory_changes == 0).then_some(cwd.as_path());
        let (operands, operation) = if literal_block {
            (Vec::new(), AccessOperation::Write)
        } else {
            let Some(paths) = file_operands(command, canonical, legacy, path_cwd) else {
                return unreadable();
            };
            paths
        };
        let Some(targets) = paths::targets(command, model, path_cwd, redirect_cwd) else {
            return unreadable();
        };
        for (path, operation) in targets
            .into_iter()
            .map(|path| (path, AccessOperation::Write))
            .chain(operands.into_iter().map(|path| (path, operation)))
        {
            // Match Bash's spelling at the permission boundary, without changing
            // how PowerShell's relative operands were resolved. Existing targets
            // keep their canonical spelling; missing DOS paths lose the prefix
            // inherited from the working directory.
            #[cfg(windows)]
            let path = std::fs::canonicalize(&path).unwrap_or_else(|_| {
                use std::path::{Component, Prefix};
                if matches!(path.components().next(), Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::VerbatimDisk(_)))
                {
                    if let Some(plain) = path
                        .to_str()
                        .and_then(crate::windows_path::non_verbatim_path_text)
                    {
                        return PathBuf::from(plain);
                    }
                }
                path
            });
            push_external_path(
                &mut asks,
                &mut seen,
                &root,
                &path,
                operation,
                read_exemption,
            );
        }
        if !literal_block {
            push_ask(&mut asks, &mut seen, bash_ask(command, canonical, legacy));
        }
    }
    if asks.is_empty() {
        asks.push(parse_failed_ask(false));
    }
    asks
}

/// Why the scan can't tell what `command` touches, for a report of the scan.
fn unreadable_reason(command: &Command, canonical: &str) -> Reason {
    let redirects = command.redirects.iter().map(|redirect| &redirect.raw);
    if shell_name(canonical) {
        Reason::StartsOtherShell
    } else if command.raw_words.iter().chain(redirects).any(|raw| {
        raw.contains('$') && !raw.eq_ignore_ascii_case("$null") && !raw.starts_with('\'')
    }) {
        Reason::Dynamic
    } else {
        Reason::Other
    }
}

pub(super) fn basename(head: &str) -> &str {
    if head.eq_ignore_ascii_case("cd\\") {
        return head;
    }
    head.rsplit(['/', '\\']).next().unwrap_or(head)
}

fn powershell_name(head: &str) -> &str {
    basename(head).trim_end_matches([' ', '.'])
}

pub(super) fn program(head: &str) -> String {
    let head = powershell_name(head).to_ascii_lowercase();
    if let Some((head, _)) = head.rsplit_once('.').filter(|(_, ext)| {
        matches!(
            *ext,
            "exe"
                | "com"
                | "bat"
                | "cmd"
                | "vbs"
                | "vbe"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "msc"
                | "cpl"
                | "ps1"
        )
    }) {
        head.to_owned()
    } else {
        head
    }
}

fn unknown_head(command: &Command) -> bool {
    let head = &command.words[0];
    let raw = &command.raw_words[0];
    !basename(head).is_ascii()
        || head.contains('\0')
        || !is_static_word(raw)
        || (command.invocation && head.starts_with('@'))
        // PowerShell expands wildcards in a path-qualified command name, so
        // the pattern would not name the program that runs. A bare name with
        // a wildcard never resolves; `?` alone is the Where-Object alias.
        || (head != "?" && head.contains(['*', '?', '[', ']']))
        || heads::module_qualified(head)
        // Name lookup may ignore trailing dots and spaces, so the spelled
        // name need not be the command that runs.
        || (heads::bare(head)
            && head.ends_with(['.', ' '])
            && !paths::location_function(head))
}

/// File operands and their access class, or `None` if the command is unreadable.
fn file_operands(
    command: &Command,
    canonical: &str,
    legacy: bool,
    cwd: Option<&Path>,
) -> Option<(Vec<PathBuf>, AccessOperation)> {
    match heads::classify(&command.words[0], canonical, legacy) {
        Head::Cmdlet(cmdlet) => {
            let bindings = cmdlets::bind(cmdlet, command)?;
            Some((paths::read_targets(&bindings, cwd), AccessOperation::Read))
        }
        Head::Location => {
            (command.words.len() == 1).then_some((Vec::new(), AccessOperation::Write))
        }
        Head::PowerShell => None,
        Head::Native => {
            if runs_unreadable_code(command, canonical, legacy) || native::unreadable(command) {
                return None;
            }
            let program = program(canonical);
            let operation = if READ_ONLY_FILE_COMMANDS.contains(&program.as_str()) {
                AccessOperation::Read
            } else {
                AccessOperation::Write
            };
            Some((paths::native_targets(command, &program, cwd), operation))
        }
    }
}

pub(super) fn is_static_word(raw: &str) -> bool {
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        // A single-quoted string uses pairs of quotes for literal quotes.
        let mut chars = raw[1..raw.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c == '\'' && chars.next() != Some('\'') {
                return false;
            }
        }
        return true;
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        // Neither interpolation nor a backtick may hide a computed operand.
        return !raw[1..raw.len() - 1].contains(['$', '"', '`']);
    }
    !raw.is_empty() && !raw.contains(['$', '(', ')', '{', '}', '\'', '"', '`'])
}

pub(super) fn is_block(raw: &str) -> bool {
    raw.starts_with('{') && raw.ends_with('}')
}

fn shell_name(name: &str) -> bool {
    matches!(
        program(name).as_str(),
        "pwsh"
            | "pwsh-preview"
            | "powershell"
            | "powershell_ise"
            | "cmd"
            | "bash"
            | "sh"
            | "dash"
            | "zsh"
            | "ksh"
            | "fish"
            | "wsl"
    )
}

/// Native programs that run code the reader can't follow: nested shells
/// (unless they get one literal script block in the same edition) and
/// program launchers.
fn runs_unreadable_code(command: &Command, canonical: &str, legacy: bool) -> bool {
    let args = &command.raw_words[1..];
    match program(canonical).as_str() {
        "dotnet" | "conhost" => true,
        "pwsh" | "powershell" => {
            let basename = powershell_name(canonical).to_ascii_lowercase();
            // Nested commands inherit the outer edition in this reader, but
            // cmdlets such as Start-Job can use a different working directory
            // in the child edition.
            !matches!(
                (legacy, basename.as_str()),
                (false, "pwsh" | "pwsh.exe" | "pwsh.com")
                    | (true, "powershell" | "powershell.exe" | "powershell.com")
            ) || !literal_child_shell(&command.words[1..], args)
        }
        name => shell_name(canonical) || native::windows_launcher(name),
    }
}

fn literal_child_shell(words: &[String], raw: &[String]) -> bool {
    let mut index = 0;
    let mut no_profile = false;
    while let Some(word) = words.get(index) {
        let option = word.trim_start_matches(['-', '/']).to_ascii_lowercase();
        if option.is_empty() || option.len() == word.len() || !is_static_word(&raw[index]) {
            return false;
        }
        match option.as_str() {
            "nologo" | "noninteractive" | "noni" => {}
            "noprofile" | "nop" => no_profile = true,
            "executionpolicy" | "ep"
                if raw
                    .get(index + 1)
                    .is_some_and(|word| is_static_word(word) && !word.starts_with('-')) =>
            {
                index += 1
            }
            _ if "command".starts_with(&option) => {
                // A profile can change the child's directory or command lookup,
                // invalidating the reader's model of the literal block.
                return no_profile && index + 2 == raw.len() && is_block(&raw[index + 1]);
            }
            // Reject other forms, including every spelling of -EncodedCommand
            // and -File, rather than trying to reimplement the host's binder.
            _ => return false,
        }
        index += 1;
    }
    // Without a literal command argument a nested shell can read code from
    // stdin, including text supplied by an earlier pipeline command.
    false
}

fn bash_ask(command: &Command, canonical: &str, legacy: bool) -> PermissionAsk {
    let mut patterns = Vec::new();
    let mut always = Vec::new();
    let mut heads = Vec::new();
    let mut push = |pattern: String| {
        if !patterns.contains(&pattern) {
            patterns.push(pattern);
        }
    };
    push(command.resource.clone());

    let raw_head_end = command.word_ends[0];
    let suffix = command
        .resource
        .char_indices()
        .scan(0, |offset, (byte, ch)| {
            let start = *offset;
            *offset += ch.len_utf16();
            Some((start, byte))
        })
        .find(|(offset, _)| *offset == raw_head_end)
        .map_or("", |(_, byte)| &command.resource[byte..]);
    let literal = &command.words[0];
    let folded = literal.to_ascii_lowercase();
    let folded_canonical = canonical.to_ascii_lowercase();
    let executable = program(literal);
    let git = (program(canonical) == "git")
        .then(|| GitCommand::powershell(&command.raw_words, &command.words))
        .flatten();
    // Alias spellings name the cmdlet only when PowerShell looks the head up.
    let alternates = heads::bare(literal)
        .then(|| aliases::alternates(canonical, legacy))
        .into_iter()
        .flatten();
    for candidate in [
        literal.as_str(),
        &folded,
        canonical,
        &folded_canonical,
        &executable,
    ]
    .into_iter()
    .chain(alternates)
    {
        push(format!("{candidate}{suffix}"));
        let mut decoded = command.words.clone();
        decoded[0] = candidate.to_owned();
        push(decoded.join(" "));
        if let Some(git) = &git {
            for saved in git.always(candidate) {
                if !always.contains(&saved) {
                    always.push(saved);
                }
            }
            heads.push(candidate);
            continue;
        }
        let prefix = format!("{} *", arity::prefix(&decoded).join(" "));
        if !always.contains(&prefix) {
            always.push(prefix);
        }
    }
    if let Some(git) = &git {
        for head in heads {
            git.add_patterns(head, &mut patterns);
        }
    }
    PermissionAsk {
        kind: PermissionKind::Bash,
        patterns,
        always,
        reason: None,
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: Vec::new(),
    }
}

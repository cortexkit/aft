use std::{collections::HashSet, path::Path};

use super::{aliases, native, paths, scan_with_effects, Command};
use crate::bash_permissions::{
    arity,
    scan::{parse_failed_ask, push_ask, push_external_path, resolve_existing},
    PermissionAsk, PermissionKind,
};

pub(in crate::bash_permissions) fn permission_asks(
    source: &str,
    project_root: &Path,
    cwd: &Path,
    legacy: bool,
) -> Vec<PermissionAsk> {
    let Ok((commands, has_unreadable_effects)) = scan_with_effects(source) else {
        return vec![parse_failed_ask(true)];
    };
    if has_unreadable_effects {
        return vec![parse_failed_ask(true)];
    }
    let Some(commands) = commands
        .into_iter()
        .map(super::ScannedCommand::into_text)
        .collect::<Option<Vec<_>>>()
    else {
        return vec![parse_failed_ask(true)];
    };
    if commands.is_empty() {
        return if source.trim().is_empty() {
            Vec::new()
        } else {
            vec![parse_failed_ask(false)]
        };
    }
    let root = resolve_existing(project_root);
    let cwd = resolve_existing(cwd);
    let names: Vec<_> = commands
        .iter()
        .map(|command| aliases::canonical(basename(&command.words[0]), legacy))
        .collect();
    let directory_changes = names
        .iter()
        .filter(|name| paths::changes_directory(name))
        .count();
    let mut asks = Vec::new();
    let mut seen = HashSet::new();
    for (command, canonical) in commands.iter().zip(names) {
        let literal_block = command.invocation && is_block(&command.raw_words[0]);
        if command.method
            || if literal_block {
                // Block arguments can become command arguments inside the body.
                command.words.len() != 1
            } else {
                unknown_head(command)
                    || runs_unreadable_code(command, canonical)
                    || native::unreadable(command, canonical, legacy)
            }
        {
            return vec![parse_failed_ask(true)];
        }
        // Nested commands are reported with their enclosing command, not in
        // execution order. A directory change can invalidate relative paths
        // anywhere else in the line, including in an argument substitution.
        let path_cwd = (directory_changes == 0
            || (directory_changes == 1 && paths::changes_directory(canonical)))
        .then_some(cwd.as_path());
        let redirect_cwd = (directory_changes == 0).then_some(cwd.as_path());
        let Some(targets) = paths::targets(command, canonical, path_cwd, redirect_cwd) else {
            return vec![parse_failed_ask(true)];
        };
        for path in targets {
            push_external_path(&mut asks, &mut seen, &root, &path, None);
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
        || (command.invocation && (head.starts_with('@') || head.contains(['*', '?', '[', ']'])))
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

fn is_block(raw: &str) -> bool {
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

fn runs_unreadable_code(command: &Command, canonical: &str) -> bool {
    let args = &command.raw_words[1..];
    match program(canonical).as_str() {
        "invoke-expression" | "add-type" | "invoke-history" | "invoke-item" | "import-module" => {
            true
        }
        "invoke-cimmethod" | "invoke-wmimethod" | "add-pssnapin" | "update-typedata"
        | "update-formatdata" | "dotnet" | "conhost" | "new-object" => true,
        // Variable cmdlets can bind names through wildcards or argument expansion.
        "set-variable" | "new-variable" | "clear-variable" | "remove-variable" => true,
        // The write targets of these commands are not part of the path model.
        "start-transcript"
        | "compress-archive"
        | "expand-archive"
        | "export-alias"
        | "export-formatdata"
        | "invoke-webrequest"
        | "invoke-restmethod"
        | "new-modulemanifest"
        | "save-module"
        | "save-help"
        | "new-itemproperty"
        | "set-itemproperty"
        | "clear-itemproperty"
        | "copy-itemproperty"
        | "move-itemproperty"
        | "remove-itemproperty"
        | "rename-itemproperty"
        | "set-acl" => true,
        "set-alias" | "new-alias" | "import-alias" | "new-psdrive" | "remove-psdrive" => {
            !args.is_empty()
        }
        "pwsh" | "powershell" => {
            let basename = powershell_name(canonical).to_ascii_lowercase();
            !matches!(
                basename.as_str(),
                "pwsh"
                    | "pwsh.exe"
                    | "pwsh.com"
                    | "powershell"
                    | "powershell.exe"
                    | "powershell.com"
            ) || !literal_child_shell(&command.words[1..], args)
        }
        "invoke-command" | "start-job" | "start-threadjob" => !literal_job(args),
        "foreach-object" => !literal_foreach(args),
        // The target or the selected verb can dispatch through a file association.
        "start-process" => true,
        _ => shell_name(canonical),
    }
}

fn literal_foreach(args: &[String]) -> bool {
    // A name passed to -MemberName (or supplied positionally) can call a
    // method on each input object. Accept only blocks whose bodies we scan.
    if args.is_empty() {
        return false;
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if !is_block(arg) {
            let Some(flag) = arg.strip_prefix('-').filter(|flag| !flag.is_empty()) else {
                return false;
            };
            let flag = flag.to_ascii_lowercase();
            if !["begin", "process", "end", "remainingscripts", "parallel"]
                .iter()
                .any(|name| name.starts_with(&flag))
                || !args.next().is_some_and(|block| is_block(block))
            {
                return false;
            }
        }
    }
    true
}

fn literal_child_shell(words: &[String], raw: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = words.get(index) {
        let option = word.trim_start_matches(['-', '/']).to_ascii_lowercase();
        if option.is_empty() || option.len() == word.len() || !is_static_word(&raw[index]) {
            return false;
        }
        match option.as_str() {
            "nologo" | "noprofile" | "nop" | "noninteractive" | "noni" => {}
            "executionpolicy" | "ep"
                if raw
                    .get(index + 1)
                    .is_some_and(|word| is_static_word(word) && !word.starts_with('-')) =>
            {
                index += 1
            }
            _ if "command".starts_with(&option) => {
                return index + 2 == raw.len() && is_block(&raw[index + 1])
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

fn literal_job(args: &[String]) -> bool {
    // These simple bindings cannot select an additional script or a file
    // through remoting parameters, splatting or an initialization script.
    match args {
        [block] => is_block(block),
        [flag, block] => flag.eq_ignore_ascii_case("-ScriptBlock") && is_block(block),
        _ => false,
    }
}

fn bash_ask(command: &Command, canonical: &str, legacy: bool) -> PermissionAsk {
    let mut patterns = Vec::new();
    let mut always = Vec::new();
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
    for candidate in [
        literal.as_str(),
        &folded,
        canonical,
        &folded_canonical,
        &executable,
    ]
    .into_iter()
    .chain(aliases::alternates(canonical, legacy))
    {
        push(format!("{candidate}{suffix}"));
        let mut decoded = command.words.clone();
        decoded[0] = candidate.to_owned();
        push(decoded.join(" "));
        let prefix = format!("{} *", arity::prefix(&decoded).join(" "));
        if !always.contains(&prefix) {
            always.push(prefix);
        }
    }
    PermissionAsk {
        kind: PermissionKind::Bash,
        patterns,
        always,
        reason: None,
        unreadable: false,
        targets: Vec::new(),
    }
}

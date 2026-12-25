use super::super::{
    executable_case::{basename, program_name},
    heredoc_args,
    indirect::{self, ShellSyntax},
    indirect_word, locale, path_lookup, redirect_args,
};
use super::words::{name_operand, path_head};
use super::{
    checked_value, children, fixed, name, protected_assignment, requires_checked_value, text,
    Checker,
};
use std::path::Path;
use tree_sitter::Node;

#[derive(Clone, Copy)]
pub(super) enum Assignment {
    Inline { builtin_read: bool },
    Local,
    Export,
}

pub(super) enum CommandCheck {
    Full,
    RecoverPaths,
}

impl Checker<'_> {
    pub(super) fn assignment(
        &mut self,
        node: Node<'_>,
        assignment: Assignment,
        local: bool,
    ) -> Option<()> {
        let target = node.child_by_field_name("name")?;
        let var = text(target, self.source);
        let protected = match assignment {
            Assignment::Inline { builtin_read: true } if var == "IFS" => false,
            Assignment::Inline { .. } | Assignment::Export => {
                protected_assignment(var, self.names.environment_ignores_case())
            }
            Assignment::Local => self.protected_local_write(var, false),
        };
        if target.kind() != "variable_name"
            || !name(var)
            || (protected && !requires_checked_value(var))
            || !children(node).any(|n| n.kind() == "=")
        {
            return None;
        }
        let value = node.child_by_field_name("value");
        if requires_checked_value(var) {
            let literal = fixed(value?, self.source)?;
            checked_value(var, &literal).then_some(())?;
            if var == "CARGO_TARGET_DIR" {
                self.cargo_target(node, assignment, literal)?;
            }
        }
        if let Some(value) = value {
            self.word(value, local)?;
        }
        Some(())
    }

    pub(super) fn declaration(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        let command = node.child(0)?.kind();
        match command {
            "export" => {}
            "local" if local => {}
            _ => return None,
        }
        let mut args = children(node).filter(Node::is_named).peekable();
        let unexport = command == "export"
            && args
                .peek()
                .is_some_and(|node| fixed(*node, self.source).as_deref() == Some("-n"));
        if unexport {
            args.next();
        }
        args.peek()?;
        for arg in args {
            if arg.kind() == "variable_assignment" {
                if command == "local"
                    && arg
                        .child_by_field_name("value")
                        .and_then(|n| fixed(n, self.source))
                        .is_some_and(|value| value.starts_with('(') && value.ends_with(')'))
                {
                    return None;
                }
                let assignment = if command == "export" {
                    Assignment::Export
                } else {
                    Assignment::Local
                };
                if unexport
                    && arg
                        .child_by_field_name("name")
                        .is_some_and(|name| locale::is_locale_name(text(name, self.source)))
                {
                    return None;
                }
                self.assignment(arg, assignment, local)?;
            } else if !(unexport
                && fixed(arg, self.source).is_some_and(|arg| {
                    name(&arg) && !protected_assignment(&arg, self.names.environment_ignores_case())
                }))
            {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn unset<'tree>(&mut self, args: impl Iterator<Item = Node<'tree>>) -> Option<()> {
        for arg in args {
            let arg = fixed(arg, self.source)?;
            let variable = name_operand(&arg)?;
            // Removing a higher-priority setting can expose a locale that
            // was shadowed when the shell was launched.
            if locale::is_locale_name(variable) {
                return None;
            }
        }
        Some(())
    }

    fn cargo_target(&mut self, node: Node<'_>, assignment: Assignment, path: String) -> Option<()> {
        let at =
            if Path::new(&path).is_relative() && matches!(assignment, Assignment::Inline { .. }) {
                let command = node.parent()?;
                let head = fixed(command.child_by_field_name("name")?, self.source)?;
                if basename(&head) != "cargo" || self.functions.contains(head.as_str()) {
                    return None;
                }
                Some(command.byte_range())
            } else {
                None
            };
        self.readable.write_dirs.push((path, at));
        Some(())
    }

    pub(super) fn command(
        &mut self,
        node: Node<'_>,
        local: bool,
        mode: CommandCheck,
    ) -> Option<()> {
        let head_node = node.child_by_field_name("name")?;
        let raw_head = text(head_node, self.source);
        // A whole `[` is literal; unlike a bracket pattern, it has no `]`.
        let head = if raw_head == "[" {
            raw_head.to_owned()
        } else {
            fixed(head_node, self.source).or_else(|| path_head(raw_head))?
        };
        // The shell keeps these words for its syntax. The parse shows one as a
        // program where it misread a compound statement, such as the loop in
        // `time for i in a; do x; done`. Its other parts are wrong then too.
        if matches!(
            raw_head,
            "for"
                | "while"
                | "until"
                | "do"
                | "done"
                | "if"
                | "then"
                | "elif"
                | "else"
                | "fi"
                | "case"
                | "esac"
                | "select"
                | "function"
        ) {
            return None;
        }
        // The host may use zsh, whose modifiers and equals expansion can
        // select an executable that the Bash parse does not show. History can
        // also rewrite !-prefixed words, unlike the parsed `!` pipeline operator.
        if head.is_empty()
            || matches!(head.as_str(), "noglob" | "nocorrect" | "-")
            || head.starts_with(['=', '!'])
        {
            return None;
        }
        // A POSIX shell or Bun Shell can run external programs with these
        // names. The directory stack model would skip asking about them.
        if matches!(self.syntax, ShellSyntax::Posix | ShellSyntax::Bun)
            && matches!(head.as_str(), "pushd" | "popd")
        {
            return None;
        }
        // Unicode case-insensitive lookup can resolve a non-ASCII spelling to
        // a different executable. Neither the parser nor the host can tell
        // which, so the scan marks the line unreadable. The command's words
        // and redirects are still checked here, so the scan can keep the asks
        // for its redirect targets and for the line's other commands, which
        // deny and folder rules match. A shell function runs in this shell,
        // where its body may change state the scan models, so calling one by
        // such a name leaves the whole line unreadable.
        let unknown_program = self.names.fold_case && !basename(&head).is_ascii();
        if unknown_program && self.functions.contains(head.as_str()) {
            return None;
        }
        // Words after a file redirect's target are arguments too. Their
        // expansions are checked with the redirect that holds them, and the
        // program models below see them in their actual positions.
        let mut args = redirect_args::arguments(node, self.source)?;
        let mut redirected = false;
        let mut assigned = false;
        for child in children(node) {
            match child.kind() {
                "command_name" if child == head_node => self.word(child, local)?,
                "variable_assignment" if !args.contains(&child) => {
                    assigned = true;
                    // The read builtin runs no external command, so it may
                    // use a temporary IFS.
                    let is_read_builtin = head == "read" && !self.functions.contains("read");
                    let assignment = self.assignment(
                        child,
                        Assignment::Inline {
                            builtin_read: is_read_builtin,
                        },
                        local,
                    );
                    // An unknown variable makes the line unreadable. It does
                    // not change the words of the command after it.
                    if matches!(mode, CommandCheck::Full) {
                        assignment?;
                    }
                }
                "file_redirect" | "heredoc_redirect" | "herestring_redirect" => {
                    redirected = true;
                    self.redirect(child, local)?;
                }
                _ if args.contains(&child) => self.word(child, local)?,
                _ => return None,
            }
        }
        for arg in heredoc_args::after_opener(node) {
            self.word(arg, local)?;
            args.push(arg);
        }
        if unknown_program {
            // The program is unknown, so its arguments have no model.
            self.readable.heads.insert(node.id(), head);
            return Some(());
        }
        // Quoting, an assignment or a redirect before `time` makes it an
        // ordinary program name rather than a reserved word.
        let bare_time = raw_head == "time" && node.start_byte() == head_node.start_byte();
        let time_keyword = bare_time
            && self.syntax == ShellSyntax::Bash
            && time_keyword_position(node, self.source);
        if bare_time && matches!(self.syntax, ShellSyntax::Bash | ShellSyntax::Posix) {
            // A keyword can change this shell, but the delegated scan can't
            // carry those changes back. Bash 3.2 can still use the keyword
            // in POSIX mode, where dash always uses the external utility.
            if self.timed_command_changes_shell(&args) {
                return None;
            }
            if !time_keyword {
                time_operands_agree(&args, self.source, self.syntax)?;
            }
        }
        self.readable.heads.insert(node.id(), head.clone());
        let shell_builtin = matches!(
            head.as_str(),
            "cd" | "pushd" | "popd" | "source" | "." | "trap" | "command"
        );
        self.readable.changes_cwd |= shell_builtin;
        self.may_change_cwd |= self.functions.contains(head.as_str()) || shell_builtin;

        // An explicit path invokes a program, not the similarly named Bash builtin.
        match head.as_str() {
            "set" => set_options(&args, self.source)?,
            "exec" => {
                // Bun Shell has no exec builtin. Rewriting the command as
                // its operand would miss the executable named exec.
                if self.syntax == ShellSyntax::Bun {
                    return None;
                }
                let redirected = redirected
                    || node.parent().is_some_and(|p| {
                        p.kind() == "redirected_statement"
                            && p.child_by_field_name("body") == Some(node)
                    });
                if args.is_empty() {
                    if !redirected {
                        return None;
                    }
                } else {
                    // The full check cannot model exec with both arguments and
                    // redirects. When looking for literal outside paths, the
                    // scanner checks redirect targets separately from argv.
                    if (redirected && matches!(mode, CommandCheck::Full))
                        || self.functions.contains("exec")
                    {
                        return None;
                    }
                    // Exec can use a prefix PATH assignment for its program
                    // lookup. The delegated scan does not receive that PATH
                    // from the special builtin's prefix.
                    if assigned {
                        return None;
                    }
                    // Exec searches PATH even for names like echo. The
                    // delegated scan treats those names as shell builtins
                    // and would not check the local executable's path.
                    if self.check_local_paths
                        && fixed(args[0], self.source)
                            .is_some_and(|target| path_lookup::bash_builtin_name(&target))
                    {
                        return None;
                    }
                    self.launcher(node, &head, &args, false, &mode)?;
                }
            }
            "source" | "." => {
                let mut args = args.iter();
                let mut path = fixed(*args.next()?, self.source)?;
                if path == "--" {
                    path = fixed(*args.next()?, self.source)?;
                }
                if path.starts_with('-') {
                    return None;
                }
                let file = indirect::CodeFile::new(path, true).ok()?;
                self.readable.code_files.insert(node.id(), vec![file]);
                self.readable.may_change_exports = true;
            }
            "trap" => {
                let mut args = args.iter();
                let mut action = fixed(*args.next()?, self.source)?;
                if action == "--" {
                    action = fixed(*args.next()?, self.source)?;
                }
                let signals = args
                    .map(|arg| fixed(*arg, self.source))
                    .collect::<Option<Vec<_>>>()?;
                if action.starts_with('-')
                    || signals.is_empty()
                    || !signals.iter().all(|sig| {
                        !implicit_trap(sig)
                            && sig.bytes().all(|b| b.is_ascii_alphanumeric())
                            && !sig.is_empty()
                    })
                {
                    return None;
                }
                // An empty action ignores the signals. An EXIT handler runs
                // only as the shell ends, after every command in it.
                if !action.is_empty() && !signals.iter().all(|sig| exit_signal(sig)) {
                    self.signal_trap();
                }
                self.readable.delegated.insert(
                    node.id(),
                    vec![indirect::Script {
                        code: action,
                        argv: false,
                        same_directory: false,
                        remote: false,
                        input_tail: false,
                        input_paths: false,
                        syntax: None,
                        quoted_argv_time: false,
                        runs_file: false,
                        folder: None,
                        changes_directory_vars: false,
                    }],
                );
                // A trap runs in this shell and may source a file between commands.
                self.readable.may_change_exports = true;
            }
            "command" => {
                // `command command trap …` still reaches the builtin.
                let target = args
                    .iter()
                    .map(|arg| fixed(*arg, self.source))
                    .find(|word| word.as_deref() != Some("command"))
                    .flatten();
                if matches!(target.as_deref(), Some("." | "source" | "trap" | "command")) {
                    self.readable.may_change_exports = true;
                }
                // The builtin it runs is scanned as a separate script, so a
                // trap handler it installs is not visible here.
                if target.as_deref().is_none_or(|target| target == "trap") {
                    self.signal_trap();
                }
                self.launcher(node, &head, &args, false, &mode)?;
            }
            "test" | "[" => self.test_words(&args, head == "[")?,
            "unset" => self.unset(args.iter().copied())?,
            "read" => {
                let has_destination = read_names(&args, self.source, |name| {
                    self.protected_local_write(name, true)
                })?;
                if !has_destination
                    && self.launch_names.is_some()
                    && self.protected_local_write("REPLY", true)
                {
                    return None;
                }
            }
            "wait" => wait_names(&args, self.source, |name| {
                self.protected_local_write(name, true)
            })?,
            "printf" => {
                if let Some(arg) = args.first() {
                    // A first word that is not a known literal could expand to
                    // `-v NAME`, and Bash evaluates an array subscript in NAME.
                    let format = fixed(*arg, self.source);
                    if format.is_none_or(|value| value.starts_with("-v")) {
                        return None;
                    }
                }
            }
            // These Bash builtins do not have a model for the shell state or
            // code they consume. An executable with an explicit path is different.
            "alias" | "unalias" | "eval" | "coproc" | "builtin" | "let" | "declare" | "local"
            | "export" | "typeset" | "readonly" | "mapfile" | "readarray" | "getopts"
            | "enable" | "hash" | "shopt" | "complete" | "compgen" | "compopt" | "select" => {
                return None
            }
            _ => {
                // macOS and some Linux distributions ship `read` and `wait`
                // executables that run the builtin of the same name, so their
                // name operands are evaluated just as the builtin's are. The
                // wrapper runs in a child shell, so no name is written here.
                match program_name(basename(&head), self.names).as_ref() {
                    "read" => {
                        read_names(&args, self.source, |_| false)?;
                    }
                    "wait" => wait_names(&args, self.source, |_| false)?,
                    _ => {}
                }
                self.launcher(node, &head, &args, time_keyword, &mode)?
            }
        }

        if self.functions.contains(head.as_str())
            || head == "trap"
            || head == "command"
                && !args
                    .first()
                    .is_some_and(|arg| fixed(*arg, self.source).as_deref() == Some("-v"))
        {
            self.readable.cwd_effects.insert(node.start_byte());
        }
        Some(())
    }

    fn signal_trap(&mut self) {
        self.readable.signal_trap = true;
    }

    /// A command after `time` that changes shell state the outer scan models:
    /// variables a later command or path depends on (PATH, exports, the cargo
    /// target folder), the working directory, traps, sourced code, or how
    /// later words are parsed and resolved. Builtins that only write ordinary
    /// variable values are left to the separate scan of the timed command.
    fn timed_command_changes_shell(&self, args: &[Node<'_>]) -> bool {
        let mut words = args
            .iter()
            .map(|arg| fixed(*arg, self.source))
            // Bash 4 and later also end the keyword's own options at `--`.
            .skip_while(|word| matches!(word.as_deref(), Some("-p" | "!" | "--")));
        let Some(word) = words.next() else {
            return false;
        };
        let Some(word) = word else {
            return true;
        };
        word.split_once('=').is_some_and(|(var, _)| name(var))
            || self.functions.contains(word.as_str())
            || matches!(
                word.as_str(),
                "." | "source"
                    | "cd"
                    | "pushd"
                    | "popd"
                    | "trap"
                    | "unset"
                    | "export"
                    | "command"
                    | "builtin"
                    | "eval"
                    | "exec"
                    | "local"
                    | "declare"
                    | "typeset"
                    | "readonly"
                    | "shopt"
                    | "alias"
                    | "unalias"
                    | "hash"
                    | "enable"
                    | "time"
            )
    }

    fn launcher(
        &mut self,
        node: Node<'_>,
        head: &str,
        args: &[Node<'_>],
        time_keyword: bool,
        mode: &CommandCheck,
    ) -> Option<()> {
        let head = indirect::quote(head);
        let raw: Vec<_> = std::iter::once(head)
            .chain(args.iter().map(|arg| text(*arg, self.source).to_owned()))
            .collect();
        let scalar = std::iter::once(true).chain(
            args.iter()
                .map(|arg| indirect_word::scalar_word(self.source, *arg)),
        );
        let passes_input_tail = self.input_tail
            && args.last().is_some_and(|arg| {
                arg.end_byte() == self.source.len()
                    && indirect::is_input_word(text(*arg, self.source))
            });
        let result = indirect::inspect(
            &raw,
            scalar,
            true,
            passes_input_tail,
            self.names,
            time_keyword,
            self.check_escape_argv,
            matches!(mode, CommandCheck::RecoverPaths),
        );
        if result.unreadable {
            return None;
        }
        self.readable.argv_needs_permission |= result.argv_needs_permission;
        if !result.scripts.is_empty() {
            self.may_change_cwd = true;
            self.readable.changes_cwd = true;
            self.readable.delegated.insert(node.id(), result.scripts);
        }
        if !result.code_files.is_empty() {
            self.may_change_cwd = true;
            self.readable.changes_cwd = true;
            self.readable
                .code_files
                .insert(node.id(), result.code_files);
        }
        self.readable
            .write_dirs
            .extend(result.write_dirs.into_iter().map(|path| {
                let at = Path::new(&path).is_relative().then(|| node.byte_range());
                (path, at)
            }));
        Some(())
    }

    /// The `test` builtin decides which words are operators only after
    /// expansion. Bash 4.2 and later evaluate an array subscript in the name
    /// operand of `-v` and `-R`, so every word that could be read as one of
    /// those operators must be known, along with the name that follows it.
    fn test_words(&self, args: &[Node<'_>], bracket: bool) -> Option<()> {
        let args = if bracket
            && args
                .last()
                .and_then(|arg| fixed(*arg, self.source))
                .as_deref()
                == Some("]")
        {
            &args[..args.len() - 1]
        } else {
            args
        };
        let known = |arg: Node<'_>| fixed(arg, self.source);
        for (index, arg) in args.iter().enumerate() {
            let next = args.get(index + 1);
            if let Some(word) = known(*arg) {
                if word == "-v" || word == "-R" {
                    if let Some(next) = next {
                        name_operand(&known(*next)?)?;
                    }
                }
                continue;
            }
            if self.value_is_integer(*arg) {
                // An integer is never an operator.
                continue;
            }
            // A word that can expand to no field or to several fields moves
            // every later word, so no position is known.
            if !indirect_word::scalar_word(self.source, *arg) {
                return None;
            }
            // Bash reads a word as an operand when the next word is a binary
            // operator with a right operand, joins or closes an expression,
            // or is absent. Anywhere else it may be read as a unary operator.
            let operand = next.is_none_or(|next| {
                known(*next).is_some_and(|next| {
                    matches!(next.as_str(), "-a" | "-o" | ")")
                        || (index + 2 < args.len() && binary_test_operator(&next))
                })
            });
            if !operand {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn test(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        // If the checked repair could not read `[` as a command, do not
        // trust a conditional tree that can hide its redirects or words.
        (node.child(0)?.kind() == "[[").then_some(())?;
        self.test_expression(node, local)
    }

    fn test_expression(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if node.kind() == "binary_expression"
            && node.child_by_field_name("operator").is_some_and(|op| {
                matches!(
                    text(op, self.source),
                    "-eq" | "-ne" | "-gt" | "-ge" | "-lt" | "-le"
                )
            })
        {
            self.number(node.child_by_field_name("left")?, local)?;
            return self.number(node.child_by_field_name("right")?, local);
        }
        if node.kind() == "unary_expression"
            && node
                .child_by_field_name("operator")
                .is_some_and(|op| matches!(text(op, self.source), "-v" | "-R"))
        {
            let arg = children(node).find(|arg| arg.is_named() && arg.kind() != "test_operator")?;
            name_operand(&fixed(arg, self.source)?)?;
        }
        for child in children(node) {
            match child.kind() {
                "[" | "]" | "[[" | "]]" | "(" | ")" | "!" | "&&" | "||" | "=" | "==" | "!="
                | "<" | ">" | "=~" | "test_operator" => {}
                "binary_expression" | "unary_expression" | "parenthesized_expression" => {
                    self.test_expression(child, local)?;
                }
                _ if child.is_named() => self.word(child, local)?,
                _ => return None,
            }
        }
        Some(())
    }
}

// Bash 3.2 and newer Bash releases accept the keyword after different tokens.
// Use it only after tokens where their rules agree.
fn time_keyword_position(mut node: Node<'_>, source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut after_newline = false;
    loop {
        if let Some(before) = node.prev_sibling() {
            let end = before.end_byte();
            let Some(gap) = bytes.get(end..node.start_byte()) else {
                return false;
            };
            after_newline |= gap.iter().enumerate().any(|(offset, &byte)| {
                byte == b'\n'
                    && (end + offset).checked_sub(1).and_then(|at| bytes.get(at)) != Some(&b'\\')
            });
            match before.kind() {
                "comment" | "\n" => {
                    after_newline |= before.kind() == "\n";
                    node = before;
                }
                // A newline or comment after a pipe continues the pipeline.
                "|" | "|&" => return false,
                ";" | "&" | "&&" | "||" | "{" | "(" | "then" | "do" | "else" | "$(" | "`"
                | "<(" | ">(" => return true,
                _ => return after_newline,
            }
        } else {
            let Some(parent) = node.parent() else {
                return true;
            };
            // A pipeline's first command or a redirect's body can share its
            // start with the parent. Walk out to find the preceding token.
            if parent.kind() != "program" && node.start_byte() != parent.start_byte() {
                return false;
            }
            node = parent;
        }
    }
}

fn time_operands_agree(args: &[Node<'_>], source: &str, syntax: ShellSyntax) -> Option<()> {
    // Both readings consume one exact `-p`. Where Bash versions disagree on
    // the keyword position, the newer keyword and the utility also share `--`.
    // POSIX keeps the narrower rule because Bash 3.2 can read the keyword there.
    let starts_with =
        |args: &[Node<'_>], option| args.first().is_some_and(|arg| text(*arg, source) == option);
    let args = if starts_with(args, "-p") {
        &args[1..]
    } else {
        args
    };
    let end_of_options = syntax == ShellSyntax::Bash && starts_with(args, "--");
    if let Some(operand) = args.get(usize::from(end_of_options)) {
        let operand = fixed(*operand, source)?;
        if operand.starts_with('!') || (!end_of_options && operand.starts_with('-')) {
            return None;
        }
    }
    Some(())
}

fn binary_test_operator(word: &str) -> bool {
    matches!(
        word,
        "=" | "=="
            | "!="
            | "<"
            | ">"
            | "-nt"
            | "-ot"
            | "-ef"
            | "-eq"
            | "-ne"
            | "-lt"
            | "-le"
            | "-gt"
            | "-ge"
    )
}

/// Bash matches the DEBUG, ERR and RETURN pseudo-signals without regard to
/// case. It rejects a `SIG` prefix on them, but refusing it too costs nothing.
fn implicit_trap(sig: &str) -> bool {
    let sig = sig.to_ascii_uppercase();
    matches!(
        sig.strip_prefix("SIG").unwrap_or(&sig),
        "DEBUG" | "ERR" | "RETURN"
    )
}

/// EXIT in any case, or signal number 0 (Bash reads `00` as 0 too). Bash and
/// dash reject `SIGEXIT`, so that spelling is treated as some other signal.
fn exit_signal(sig: &str) -> bool {
    sig.eq_ignore_ascii_case("EXIT") || !sig.is_empty() && sig.bytes().all(|b| b == b'0')
}

fn set_options(args: &[Node<'_>], source: &str) -> Option<()> {
    let mut args = args.iter().peekable();
    args.peek()?;
    while let Some(node) = args.next() {
        let option = fixed(*node, source)?;
        if option == "--" {
            return Some(());
        }
        let sign = option.as_bytes().first()?;
        let flags = option.get(1..)?.as_bytes();
        if !matches!(sign, b'-' | b'+') || flags.is_empty() {
            return None;
        }
        for (index, flag) in flags.iter().enumerate() {
            match flag {
                b'e' | b'u' | b'x' => {}
                b'o' if *sign == b'-' && index + 1 == flags.len() => {
                    let option = fixed(*args.next()?, source)?;
                    if !matches!(option.as_str(), "pipefail" | "errexit" | "nounset") {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(())
}

fn read_names(args: &[Node<'_>], source: &str, protected: impl Fn(&str) -> bool) -> Option<bool> {
    let mut args = args.iter();
    let mut options = true;
    let mut has_destination = false;
    while let Some(arg) = args.next() {
        let value = fixed(*arg, source)?;
        if options && value == "--" {
            options = false;
        } else if options && value.starts_with('-') {
            let mut flags = value[1..].chars().peekable();
            flags.peek()?;
            while let Some(flag) = flags.next() {
                match flag {
                    'r' | 's' | 'e' | 'E' => {}
                    'p' | 'd' | 'u' | 't' | 'n' | 'N' | 'i' => {
                        if flags.peek().is_none() {
                            args.next()?;
                        }
                        break;
                    }
                    _ => return None,
                }
            }
        } else {
            options = false;
            has_destination = true;
            if protected(name_operand(&value)?) {
                return None;
            }
        }
    }
    Some(has_destination)
}

fn wait_names(args: &[Node<'_>], source: &str, protected: impl Fn(&str) -> bool) -> Option<()> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = fixed(*arg, source)?;
        if value == "--" || !value.starts_with('-') || value == "-" {
            break;
        }
        for (index, flag) in value[1..].char_indices() {
            match flag {
                'f' | 'n' => {}
                'p' => {
                    let attached = &value[index + 2..];
                    let target = if attached.is_empty() {
                        fixed(*args.next()?, source)?
                    } else {
                        attached.to_owned()
                    };
                    if protected(name_operand(&target)?) {
                        return None;
                    }
                    break;
                }
                _ => return None,
            }
        }
    }
    Some(())
}

use super::super::{
    executable_case::{basename, fold_basename},
    heredoc_args, indirect, indirect_word, locale,
};
use super::words::{name_operand, path_head, simple_name};
use super::{
    checked_value, children, fields, fixed, integer, name, protected_assignment,
    requires_checked_value, shell_written, text, Checker, PrefixScope, State, Value,
};
use std::path::Path;
use tree_sitter::Node;

#[derive(Clone, Copy)]
pub(super) enum Assignment {
    Inline { builtin_read: bool },
    Local,
    Export,
}

impl Checker<'_> {
    pub(super) fn assignment(
        &mut self,
        node: Node<'_>,
        state: &mut State,
        assignment: Assignment,
        local: bool,
    ) -> Option<()> {
        let target = node.child_by_field_name("name")?;
        let var = text(target, self.source);
        let protected = match assignment {
            Assignment::Inline { builtin_read: true } if var == "IFS" => false,
            Assignment::Inline { .. } | Assignment::Export => protected_assignment(var),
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
        let proven = if let Some(value) = value {
            self.word(value, state, local)?;
            self.proven(Some(value), state)
        } else {
            self.proven(None, state)
        };
        if matches!(var, "RANDOM" | "SRANDOM")
            && !match &proven {
                Some(Value::Integer) => true,
                Some(Value::Literal(value)) => integer(value),
                None => false,
            }
        {
            return None;
        }
        if !matches!(assignment, Assignment::Inline { .. }) {
            self.track(state, var, proven);
        }
        Some(())
    }

    /// The value an assignment stores, when the scanner can prove it.
    fn proven(&self, value: Option<Node<'_>>, state: &State) -> Option<Value> {
        let Some(value) = value else {
            return Some(Value::Literal(String::new()));
        };
        if self.value_is_integer(value, state) {
            Some(Value::Integer)
        } else {
            fixed(value, self.source).map(Value::Literal)
        }
    }

    fn track(&self, state: &mut State, var: &str, proven: Option<Value>) {
        state.values.remove(var);
        if let Some(proven) = proven.filter(|_| !shell_written(var)) {
            state.values.insert(var.to_owned(), proven);
        }
    }

    /// In a POSIX-mode shell an assignment written before a special built-in
    /// stays set after it. The built-in's words were expanded first, so this
    /// runs after they are checked and before the built-in's own effect
    /// (`x=1 unset x` leaves `x` unset).
    fn special_builtin_prefixes(&self, node: Node<'_>, head: &str, state: &mut State) {
        if self.prefix_scope == PrefixScope::Temporary
            || !matches!(
                head,
                ":" | "."
                    | "break"
                    | "continue"
                    | "eval"
                    | "exec"
                    | "exit"
                    | "export"
                    | "readonly"
                    | "return"
                    | "set"
                    | "shift"
                    | "times"
                    | "trap"
                    | "unset"
            )
        {
            return;
        }
        let args = fields(node, "argument");
        for child in children(node) {
            if child.kind() != "variable_assignment" || args.contains(&child) {
                continue;
            }
            let Some(target) = child.child_by_field_name("name") else {
                continue;
            };
            let var = text(target, self.source);
            let proven = match self.prefix_scope {
                PrefixScope::Persistent => self.proven(child.child_by_field_name("value"), state),
                _ => None,
            };
            self.track(state, var, proven);
        }
    }

    pub(super) fn declaration(
        &mut self,
        node: Node<'_>,
        state: &mut State,
        local: bool,
    ) -> Option<()> {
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
                self.assignment(arg, state, assignment, local)?;
            } else if !(unexport
                && fixed(arg, self.source)
                    .is_some_and(|arg| name(&arg) && !protected_assignment(&arg)))
            {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn unset<'tree>(
        &mut self,
        args: impl Iterator<Item = Node<'tree>>,
        state: &mut State,
    ) -> Option<()> {
        for arg in args {
            let arg = fixed(arg, self.source)?;
            let variable = name_operand(&arg)?;
            // Removing a higher-priority setting can expose a locale that
            // was shadowed when the shell was launched.
            if locale::is_locale_name(variable) {
                return None;
            }
            state.values.remove(variable);
        }
        Some(())
    }

    fn bound(&self, node: Node<'_>, state: &State) -> Option<String> {
        let var = simple_name(node, self.source)?;
        if shell_written(var) {
            return None;
        }
        let Value::Literal(value) = state.values.get(var)? else {
            return None;
        };
        let quoted = text(node, self.source).starts_with('"');
        let value = (!value.is_empty()
            && (quoted
                || value
                    .bytes()
                    .all(|b| !b.is_ascii_whitespace() && !b"*?[".contains(&b))))
        .then(|| value.clone());
        if value.is_some() {
            self.used_state.set(true);
        }
        value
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

    pub(super) fn command(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let head_node = node.child_by_field_name("name")?;
        let raw_head = text(head_node, self.source);
        let head = fixed(head_node, self.source)
            .or_else(|| path_head(raw_head))
            .or_else(|| self.bound(head_node, state))?;
        // The host may use zsh, whose modifiers and equals expansion can
        // select an executable that the Bash parse does not show. History can
        // also rewrite !-prefixed words, unlike the parsed `!` pipeline operator.
        if head.is_empty()
            || matches!(head.as_str(), "noglob" | "nocorrect" | "-")
            || head.starts_with(['=', '!'])
        {
            return None;
        }
        // Unicode case-insensitive lookup can resolve a non-ASCII spelling to
        // a different executable. Neither the parser nor the host can tell which.
        if self.fold_executable_case && !basename(&head).is_ascii() {
            return None;
        }
        let mut args = fields(node, "argument");
        let mut redirected = false;
        for child in children(node) {
            match child.kind() {
                "command_name" if child == head_node => self.word(child, state, local)?,
                "variable_assignment" if !args.contains(&child) => {
                    // The read builtin runs no external command. It may use
                    // a temporary IFS, and its result invalidates tracked values.
                    let is_read_builtin = head == "read" && !self.functions.contains("read");
                    self.assignment(
                        child,
                        state,
                        Assignment::Inline {
                            builtin_read: is_read_builtin,
                        },
                        local,
                    )?;
                }
                "file_redirect" | "heredoc_redirect" | "herestring_redirect" => {
                    redirected = true;
                    self.redirect(child, state, local)?;
                }
                _ if args.contains(&child) => self.word(child, state, local)?,
                _ => return None,
            }
        }
        for arg in heredoc_args::after_opener(node) {
            self.word(arg, state, local)?;
            args.push(arg);
        }
        self.special_builtin_prefixes(node, &head, state);
        // The `time` keyword runs its command in this shell, but the scanner
        // checks that command as a separate script, so an assignment,
        // `cd`, `trap`, `read` or `unset` there would go unseen here.
        if raw_head == "time" && self.timed_command_changes_shell(&args, state) {
            return None;
        }
        self.readable.heads.insert(node.id(), head.clone());
        self.may_change_cwd |= self.functions.contains(head.as_str())
            || matches!(
                head.as_str(),
                "cd" | "pushd" | "popd" | "source" | "." | "trap" | "command"
            );

        // An explicit path invokes a program, not the similarly named Bash builtin.
        match head.as_str() {
            "set" => set_options(&args, self.source)?,
            "exec" => {
                if !args.is_empty()
                    || !(redirected
                        || node.parent().is_some_and(|p| {
                            p.kind() == "redirected_statement"
                                && p.child_by_field_name("body") == Some(node)
                        }))
                {
                    return None;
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
                self.may_unset_specials = true;
                state.values.clear();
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
                        same_directory: false,
                        remote: false,
                        input_tail: false,
                        syntax: None,
                    }],
                );
                // A trap runs in this shell and may source a file between commands.
                self.readable.may_change_exports = true;
                state.values.clear();
            }
            "command" => {
                // `command command trap …` still reaches the builtin.
                let target = args
                    .iter()
                    .map(|arg| fixed(*arg, self.source).or_else(|| self.bound(*arg, state)))
                    .find(|word| word.as_deref() != Some("command"))
                    .flatten();
                if matches!(target.as_deref(), Some("." | "source" | "trap" | "command")) {
                    self.readable.may_change_exports = true;
                }
                // The builtin it runs is scanned as a separate script, so its
                // trap handler or unset name is not visible here.
                if target.as_deref().is_none_or(|target| target == "trap") {
                    self.signal_trap();
                }
                if target.as_deref() != Some("-v") {
                    self.may_unset_specials = true;
                }
                self.launcher(node, &head, &args, state)?;
                state.values.clear();
            }
            "test" | "[" => self.test_words(&args, head == "[", state)?,
            "unset" => self.unset(args.iter().copied(), state)?,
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
                state.values.clear();
            }
            "wait" => wait_names(&args, self.source, |name| {
                self.protected_local_write(name, true)
            })?,
            "printf" => {
                if let Some(arg) = args.first() {
                    // A first word that is not a known literal could expand to
                    // `-v NAME`, and Bash evaluates an array subscript in NAME.
                    let format = fixed(*arg, self.source).or_else(|| self.bound(*arg, state));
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
                match fold_basename(basename(&head), self.fold_executable_case).as_ref() {
                    "read" => {
                        read_names(&args, self.source, |_| false)?;
                    }
                    "wait" => wait_names(&args, self.source, |_| false)?,
                    _ => {}
                }
                self.launcher(node, &head, &args, state)?
            }
        }

        if self.functions.contains(head.as_str())
            || matches!(
                head.as_str(),
                "return" | "break" | "continue" | "exit" | "wait"
            )
        {
            state.values.clear();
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
        self.may_unset_specials = true;
    }

    fn timed_command_changes_shell(&self, args: &[Node<'_>], state: &State) -> bool {
        let mut words = args
            .iter()
            .map(|arg| fixed(*arg, self.source).or_else(|| self.bound(*arg, state)))
            .skip_while(|word| matches!(word.as_deref(), Some("-p" | "!")));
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
                    | "read"
                    | "unset"
                    | "export"
                    | "wait"
                    | "set"
                    | "shift"
                    | "exit"
                    | "return"
                    | "break"
                    | "continue"
                    | "command"
                    | "builtin"
                    | "eval"
                    | "exec"
                    | "printf"
                    | "local"
                    | "declare"
                    | "typeset"
                    | "readonly"
                    | "let"
                    | "getopts"
                    | "mapfile"
                    | "readarray"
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
        state: &State,
    ) -> Option<()> {
        let head = indirect::quote(head);
        let raw: Vec<_> = std::iter::once(head)
            .chain(args.iter().map(|arg| {
                let raw = text(*arg, self.source);
                self.bound(*arg, state)
                    .filter(|value| {
                        value
                            .split_once('=')
                            .is_none_or(|(name, _)| !requires_checked_value(name))
                    })
                    .map_or_else(|| raw.to_owned(), |value| indirect::quote(&value))
            }))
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
            self.fold_executable_case,
        );
        if result.unreadable {
            return None;
        }
        if !result.scripts.is_empty() {
            self.may_change_cwd = true;
            self.readable.delegated.insert(node.id(), result.scripts);
        }
        if !result.code_files.is_empty() {
            self.may_change_cwd = true;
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
    fn test_words(&self, args: &[Node<'_>], bracket: bool, state: &State) -> Option<()> {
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
        let known = |arg: Node<'_>| {
            if arg.is_named() {
                fixed(arg, self.source).or_else(|| self.bound(arg, state))
            } else {
                // Operator tokens of a parsed `[ ... ]` expression.
                Some(text(arg, self.source).to_owned())
            }
        };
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
            if self.value_is_integer(*arg, state) {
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

    pub(super) fn test(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let double = match node.child(0)?.kind() {
            "[[" => true,
            "[" => false,
            _ => return None,
        };
        if !double {
            // `[` is the test builtin, which sees the words only after
            // expansion, whatever structure the grammar gives them.
            let mut words = Vec::new();
            test_leaves(node, &mut words);
            self.test_words(&words, false, state)?;
        }
        self.test_expression(node, state, local, double)
    }

    fn test_expression(
        &mut self,
        node: Node<'_>,
        state: &mut State,
        local: bool,
        double: bool,
    ) -> Option<()> {
        if node.kind() == "binary_expression"
            && double
            && node.child_by_field_name("operator").is_some_and(|op| {
                matches!(
                    text(op, self.source),
                    "-eq" | "-ne" | "-gt" | "-ge" | "-lt" | "-le"
                )
            })
        {
            self.number(node.child_by_field_name("left")?, state, local)?;
            return self.number(node.child_by_field_name("right")?, state, local);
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
                    self.test_expression(child, state, local, double)?;
                }
                _ if child.is_named() => self.word(child, state, local)?,
                _ => return None,
            }
        }
        Some(())
    }
}

fn test_leaves<'tree>(node: Node<'tree>, words: &mut Vec<Node<'tree>>) {
    for child in children(node) {
        match child.kind() {
            "[" | "]" => {}
            "binary_expression" | "unary_expression" | "parenthesized_expression" => {
                test_leaves(child, words);
            }
            _ => words.push(child),
        }
    }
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

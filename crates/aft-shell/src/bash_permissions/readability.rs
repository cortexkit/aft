//! Only shell syntax the permission scanner can account for is readable.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use tree_sitter::Node;

mod commands;
mod numbers;
mod words;
use super::indirect::ShellSyntax;
use commands::Assignment;
pub(super) use numbers::integer;
use words::{children, fields, fixed, name, text};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Literal(String),
    Integer,
}

#[derive(Clone, Default)]
struct State {
    values: HashMap<String, Value>,
}

impl State {
    fn join(&mut self, other: &Self) {
        self.values
            .retain(|name, value| other.values.get(name) == Some(value));
    }
}

#[derive(Default)]
pub(super) struct Readable {
    heads: HashMap<usize, String>,
    delegated: HashMap<usize, Vec<super::indirect::Script>>,
    code_files: HashMap<usize, Vec<super::indirect::CodeFile>>,
    cwd_effects: HashSet<usize>,
    may_change_exports: bool,
    write_dirs: Vec<(String, Option<Range<usize>>)>,
    signal_trap: bool,
}

impl Readable {
    pub(super) fn head(&self, node: Node<'_>) -> Option<&str> {
        self.heads.get(&node.id()).map(String::as_str)
    }

    pub(super) fn delegated(&self, node: Node<'_>) -> &[super::indirect::Script] {
        self.delegated.get(&node.id()).map_or(&[], Vec::as_slice)
    }

    pub(super) fn code_files(&self, node: Node<'_>) -> &[super::indirect::CodeFile] {
        self.code_files.get(&node.id()).map_or(&[], Vec::as_slice)
    }

    pub(super) fn needs_code_cwd(&self) -> bool {
        !self.code_files.is_empty() || !self.delegated.is_empty() || !self.write_dirs.is_empty()
    }

    pub(super) fn write_dirs(&self) -> &[(String, Option<Range<usize>>)] {
        &self.write_dirs
    }

    pub(super) fn unknown_cwd_effect(&self, node: Node<'_>) -> bool {
        self.cwd_effects.contains(&node.start_byte())
    }

    /// A trap handler installed for a signal other than EXIT can run between
    /// any two commands, and it may change directory there. No path in the
    /// line can then be resolved against a working directory the scanner tracked.
    pub(super) fn signal_trap(&self) -> bool {
        self.signal_trap
    }
}

/// How an assignment written before a POSIX special built-in (`x=1 :`) behaves.
/// Bash keeps it for that one command; a POSIX-mode shell keeps it afterwards.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrefixScope {
    Temporary,
    Persistent,
    /// The shell may or may not be in POSIX mode, so the value is unknown.
    Unknown,
}

struct Checker<'a> {
    source: &'a str,
    input_tail: bool,
    fold_executable_case: bool,
    launch_names: Option<&'a HashSet<String>>,
    functions: HashSet<&'a str>,
    unstable: HashSet<String>,
    may_change_cwd: bool,
    prefix_scope: PrefixScope,
    /// A command can unset a shell-maintained integer such as SECONDS where
    /// the scanner cannot see it (`command unset`, a sourced file, a trap).
    may_unset_specials: bool,
    /// Some decision relied on a value tracked in `State`.
    used_state: Cell<bool>,
    /// Some decision relied on a shell-maintained integer such as SECONDS.
    used_special: Cell<bool>,
    readable: Readable,
}

pub(super) fn check(
    root: Node<'_>,
    source: &str,
    input_tail: bool,
    syntax: ShellSyntax,
    fold_executable_case: bool,
    launch_names: Option<&HashSet<String>>,
) -> Option<Readable> {
    // The Bash grammar does not model zsh, whether it runs the line or a payload.
    if syntax == ShellSyntax::Zsh {
        return None;
    }
    if source.bytes().any(|b| matches!(b, b'\0' | b'\r' | 11 | 12)) {
        return None;
    }
    if syntax == ShellSyntax::Posix && has_posix_divergence(root) {
        return None;
    }
    if syntax == ShellSyntax::Bun && !bun_simple_commands(root, source) {
        return None;
    }
    let classify = |launch_names: Option<&HashSet<String>>| {
        // Only a launch whose environment names are known proves Bash did not
        // inherit POSIXLY_CORRECT or SHELLOPTS=posix (`bounded_bash_names`
        // returns no name set when either is present).
        let prefix_scope = match syntax {
            ShellSyntax::Bash if launch_names.is_some() => PrefixScope::Temporary,
            ShellSyntax::Posix => PrefixScope::Persistent,
            _ => PrefixScope::Unknown,
        };
        let mut checker = Checker {
            source,
            input_tail,
            fold_executable_case,
            launch_names,
            functions: HashSet::new(),
            unstable: HashSet::new(),
            may_change_cwd: false,
            prefix_scope,
            may_unset_specials: false,
            used_state: Cell::new(false),
            used_special: Cell::new(false),
            readable: Readable::default(),
        };
        checker.gather(root);
        checker.statement(root, &mut State::default(), false)?;
        // A signal trap's handler can rewrite any variable between two
        // commands, after the scanner last saw an assignment. Nothing the
        // line proves about a variable then holds, wherever the trap is
        // installed relative to the use (loops and functions reorder them).
        let used_value = checker.used_state.get() || checker.used_special.get();
        if checker.readable.signal_trap && used_value
            || checker.may_unset_specials && checker.used_special.get()
        {
            return None;
        }
        // A persistent relative environment path is resolved when Cargo
        // starts, not when the shell makes the assignment. A delegated
        // program can use a directory the outer scanner cannot establish.
        if checker.may_change_cwd
            && checker
                .readable
                .write_dirs
                .iter()
                .any(|(path, at)| at.is_none() && Path::new(path).is_relative())
        {
            return None;
        }
        Some(checker.readable)
    };
    let readable = classify(launch_names)?;
    if launch_names.is_some() && readable.may_change_exports {
        // A sourced file can export names that weren't in the initial environment.
        classify(None)
    } else {
        Some(readable)
    }
}

fn bun_simple_commands(node: Node<'_>, source: &str) -> bool {
    // Bun Shell isn't Bash. Only compare the part of its grammar that uses
    // simple, literal argv and ordinary pipeline and list operators.
    match node.kind() {
        "program" | "list" | "pipeline" => children(node).all(|child| {
            matches!(child.kind(), ";" | "&&" | "||" | "|") || bun_simple_commands(child, source)
        }),
        "command" => {
            let head = node.child_by_field_name("name");
            let args = fields(node, "argument");
            children(node).all(|child| {
                (Some(child) == head || args.contains(&child))
                    && !text(child, source).contains(['\\', '`', '$'])
                    && fixed(child, source).is_some()
            })
        }
        _ => false,
    }
}

fn has_posix_divergence(node: Node<'_>) -> bool {
    // A POSIX shell may tokenize $'…' as an ordinary quoted word, (( as
    // nested subshells, and [[ as a command with shell operators after it.
    matches!(node.kind(), "ansi_c_string" | "c_style_for_statement")
        || (node.kind() == "compound_statement" && node.child(0).is_some_and(|n| n.kind() == "(("))
        || (node.kind() == "test_command" && node.child(0).is_some_and(|n| n.kind() == "[["))
        || children(node)
            .filter(Node::is_named)
            .any(has_posix_divergence)
}

impl<'a> Checker<'a> {
    fn gather(&mut self, node: Node<'_>) {
        if node.kind() == "function_definition" {
            if let Some(head) = node.child_by_field_name("name") {
                self.functions.insert(text(head, self.source));
            }
        }
        if matches!(
            node.kind(),
            "variable_assignment" | "for_statement" | "declaration_command" | "unset_command"
        ) {
            let candidates = if node.kind() == "for_statement" {
                node.child_by_field_name("variable")
                    .into_iter()
                    .collect::<Vec<_>>()
            } else if node.kind() == "variable_assignment" {
                node.child_by_field_name("name")
                    .into_iter()
                    .collect::<Vec<_>>()
            } else {
                children(node).filter(Node::is_named).collect()
            };
            for candidate in candidates {
                if let Some(var) = fixed(candidate, self.source).filter(|value| name(value)) {
                    self.unstable.insert(var);
                }
            }
        }
        for child in children(node).filter(Node::is_named) {
            self.gather(child);
        }
    }

    fn statement(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        if node.is_error() || node.is_missing() {
            return None;
        }
        match node.kind() {
            "program" | "do_group" | "else_clause" => self.sequence(node, state, local),
            "compound_statement" if node.child(0)?.kind() == "((" => {
                self.arithmetic(node, state, local)
            }
            "compound_statement" => self.sequence(node, state, local),
            "subshell" | "command_substitution" | "process_substitution" => {
                self.sequence(node, &mut state.clone(), local)
            }
            "negated_command" | "pipeline" => {
                for child in children(node) {
                    match child.kind() {
                        "!" | "|" | "|&" => {}
                        _ if child.is_named() => {
                            self.statement(child, &mut state.clone(), local)?
                        }
                        _ => return None,
                    }
                }
                state.values.clear();
                Some(())
            }
            "list" => {
                let mut first = true;
                for child in children(node) {
                    match child.kind() {
                        "&&" | "||" => {}
                        _ if child.is_named() && first => {
                            self.statement(child, state, local)?;
                            first = false;
                        }
                        _ if child.is_named() => {
                            let mut right = state.clone();
                            self.statement(child, &mut right, local)?;
                            state.join(&right);
                        }
                        _ => return None,
                    }
                }
                Some(())
            }
            "if_statement" | "elif_clause" => self.branch(node, state, local),
            "case_statement" => self.case(node, state, local),
            "for_statement" | "while_statement" | "c_style_for_statement" => {
                self.loop_statement(node, state, local)
            }
            "function_definition" => {
                let head = node.child_by_field_name("name")?;
                let body = node.child_by_field_name("body")?;
                name(text(head, self.source)).then_some(())?;
                let mut function = State::default();
                for child in children(node) {
                    match child.kind() {
                        "function" | "(" | ")" => {}
                        _ if child == head => {}
                        _ if child == body => self.statement(child, &mut function, true)?,
                        "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                            self.redirect(child, &mut function, true)?;
                        }
                        _ => return None,
                    }
                }
                Some(())
            }
            "redirected_statement" => {
                let body = node.child_by_field_name("body");
                for child in children(node) {
                    if Some(child) == body {
                        self.statement(child, state, local)?;
                    } else {
                        self.redirect(child, state, local)?;
                    }
                }
                Some(())
            }
            "command" => self.command(node, state, local),
            "declaration_command" => self.declaration(node, state, local),
            "unset_command" => self.unset(children(node).filter(Node::is_named), state),
            "variable_assignment" => self.assignment(node, state, Assignment::Local, local),
            "variable_assignments" => {
                for child in children(node) {
                    self.assignment(child, state, Assignment::Local, local)?;
                }
                Some(())
            }
            "test_command" => self.test(node, state, local),
            "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                self.redirect(node, state, local)
            }
            "comment" => Some(()),
            _ => None,
        }
    }

    fn sequence(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let mut items = children(node).peekable();
        while let Some(child) = items.next() {
            match child.kind() {
                ";" | "&" | "{" | "}" | "(" | ")" | "$(" | "`" | "<(" | ">(" | "do" | "done"
                | "else" => {}
                _ if child.is_named() => {
                    if items.peek().is_some_and(|next| next.kind() == "&") {
                        self.statement(child, &mut state.clone(), local)?;
                    } else {
                        self.statement(child, state, local)?;
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn branch(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let mut success = None;
        let mut alternatives = Vec::new();
        for child in children(node) {
            match child.kind() {
                "if" | "elif" | "fi" | ";" => {}
                "then" => success = Some(state.clone()),
                "elif_clause" | "else_clause" => alternatives.push(child),
                _ if child.is_named() => {
                    let flow = success.as_mut().unwrap_or(state);
                    self.statement(child, flow, local)?;
                }
                _ => return None,
            }
        }
        let mut joined = success?;
        if !alternatives.iter().any(|n| n.kind() == "else_clause") {
            joined.join(state);
        }
        for child in alternatives {
            let mut other = state.clone();
            self.statement(child, &mut other, local)?;
            joined.join(&other);
        }
        *state = joined;
        Some(())
    }

    fn case(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let value = node.child_by_field_name("value")?;
        self.word(value, state, local)?;
        let mut result = state.clone();
        for child in children(node) {
            if child == value {
                continue;
            }
            match child.kind() {
                "case" | "in" | "esac" => {}
                "case_item" => {
                    let mut body = false;
                    let mut branch = state.clone();
                    for part in children(child) {
                        match part.kind() {
                            ")" => body = true,
                            "(" | "|" | ";" | ";;" => {}
                            _ if part.is_named() && body => {
                                self.statement(part, &mut branch, local)?
                            }
                            _ if part.is_named() => self.word(part, &mut branch, local)?,
                            _ => return None,
                        }
                    }
                    result.join(&branch);
                }
                _ => return None,
            }
        }
        *state = result;
        Some(())
    }

    fn loop_statement(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        let body = node.child_by_field_name("body")?;
        self.forget_loop_writes(body, state);
        for condition in fields(node, "condition") {
            self.forget_loop_writes(condition, state);
        }
        let variable = node.child_by_field_name("variable");
        let variable = variable.map(|node| text(node, self.source));
        if let Some(variable) = variable {
            if !name(variable) || self.protected_local_write(variable, false) {
                return None;
            }
            state.values.remove(variable);
        }
        let values = fields(node, "value");
        let integer_loop = !values.is_empty()
            && values
                .iter()
                .all(|word| fixed(*word, self.source).is_some_and(|value| integer(&value)));
        let mut inside = state.clone();
        match node.kind() {
            "for_statement" if children(node).any(|n| n.kind() == "in") => {
                for child in children(node) {
                    match child.kind() {
                        "for" | "in" | ";" => {}
                        "variable_name" if node.child_by_field_name("variable") == Some(child) => {}
                        _ if child == body => {
                            // Bash rewrites `_` (and the other names in
                            // SHELL_WRITTEN_NAMES) after the loop assigns it.
                            if integer_loop && !shell_written(variable?) {
                                inside.values.insert(variable?.to_owned(), Value::Integer);
                            }
                            self.statement(child, &mut inside, local)?;
                        }
                        _ if values.contains(&child) => self.word(child, &mut inside, local)?,
                        _ => return None,
                    }
                }
            }
            "while_statement" => {
                for child in children(node) {
                    match child.kind() {
                        "while" | "until" | ";" => {}
                        _ if child.is_named() => self.statement(child, &mut inside, local)?,
                        _ => return None,
                    }
                }
            }
            "c_style_for_statement" => {
                let initializer = node.child_by_field_name("initializer");
                let condition = node.child_by_field_name("condition");
                let update = node.child_by_field_name("update");
                for child in children(node) {
                    match child.kind() {
                        "for" | "((" | "))" | ";" => {}
                        _ if child == body => self.statement(child, &mut inside, local)?,
                        _ if Some(child) == initializer
                            && child.kind() == "variable_assignment" =>
                        {
                            self.assignment(child, &mut inside, Assignment::Local, local)?;
                            self.number(child.child_by_field_name("value")?, &mut inside, local)?;
                        }
                        _ if [initializer, condition, update].contains(&Some(child)) => {
                            self.number(child, &mut inside, local)?;
                        }
                        _ => return None,
                    }
                }
                for field in [initializer, condition, update].into_iter().flatten() {
                    self.forget_loop_writes(field, state);
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn forget_loop_writes(&self, node: Node<'_>, state: &mut State) {
        if node.kind() == "variable_assignment" {
            if let Some(target) = node.child_by_field_name("name") {
                state.values.remove(text(target, self.source));
            }
        }
        if matches!(
            node.kind(),
            "binary_expression" | "unary_expression" | "postfix_expression"
        ) && children(node).any(|child| {
            matches!(
                child.kind(),
                "=" | "+="
                    | "-="
                    | "*="
                    | "/="
                    | "%="
                    | "<<="
                    | ">>="
                    | "&="
                    | "^="
                    | "|="
                    | "++"
                    | "--"
            )
        }) {
            if let Some(target) = node
                .child_by_field_name("left")
                .or_else(|| node.named_child(0))
            {
                state.values.remove(text(target, self.source));
            }
        }
        if node.kind() == "command" {
            let head = node
                .child_by_field_name("name")
                .and_then(|n| fixed(n, self.source));
            if head.as_deref().is_none_or(|head| {
                self.functions.contains(head)
                    || matches!(
                        head,
                        "source" | "." | "read" | "unset" | "command" | "trap" | "printf"
                    )
            }) {
                state.values.clear();
            }
        }
        if matches!(node.kind(), "declaration_command" | "unset_command") {
            for child in children(node).filter(Node::is_named) {
                if let Some(target) = child.child_by_field_name("name") {
                    state.values.remove(text(target, self.source));
                } else if let Some(target) = fixed(child, self.source) {
                    state.values.remove(&target);
                }
            }
        }
        for child in children(node).filter(Node::is_named) {
            self.forget_loop_writes(child, state);
        }
    }
}

pub(super) fn protected_assignment(name: &str) -> bool {
    requires_checked_value(name)
        || SHELL_CONTROL_NAMES.contains(&name)
        || aft_base::bash_env::is_code_bearing_shell_name(name, false)
}

pub(super) fn requires_checked_value(name: &str) -> bool {
    super::locale::is_locale_name(name)
        || matches!(
            name,
            "GIT_PAGER" | "GIT_EDITOR" | "GIT_SEQUENCE_EDITOR" | "CARGO_TARGET_DIR"
        )
}

pub(super) fn checked_value(name: &str, value: &str) -> bool {
    match name {
        "GIT_PAGER" => value == "cat",
        "GIT_EDITOR" | "GIT_SEQUENCE_EDITOR" => matches!(value, "true" | ":"),
        "CARGO_TARGET_DIR" => !value.is_empty() && !value.contains('\0'),
        _ => super::locale::safe_literal(value),
    }
}

/// The shell can rewrite these parameters without an assignment in the line:
/// `_` after every command, REPLY from `read` or `select`, PIPESTATUS after
/// every pipeline, BASH_SUBSHELL in a subshell, COLUMNS and LINES after a
/// child exits (checkwinsize), and so on. Bash ignores assignments to some
/// (GROUPS) and discards them for others (readonly UID). A value written by
/// the line is never trusted for them. SECONDS, RANDOM, LINENO and PPID still
/// count as integers while the shell maintains them (`numbers::shell_integer`).
pub(super) fn shell_written(name: &str) -> bool {
    SHELL_WRITTEN_NAMES.contains(&name)
        || name.starts_with("COMP_")
        || name.starts_with("READLINE_")
}

const SHELL_WRITTEN_NAMES: &[&str] = &[
    "_",
    "BASH_ALIASES",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_ARGV0",
    "BASH_CMDS",
    "BASH_COMMAND",
    "BASH_LINENO",
    "BASH_REMATCH",
    "BASH_SOURCE",
    "BASH_SUBSHELL",
    "BASH_TRAPSIG",
    "BASHPID",
    "COLUMNS",
    "COPROC",
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "LINENO",
    "LINES",
    "MAPFILE",
    "OLDPWD",
    "OPTARG",
    "OPTIND",
    "PIPESTATUS",
    "PPID",
    "PWD",
    "RANDOM",
    "REPLY",
    "SECONDS",
    "SRANDOM",
    "UID",
];

// These variables can change shell behavior or expansion without being exported.
// PATH retains its explicit policy exception. SECONDS is not a control variable:
// writing it only resets the elapsed-time counter.
const SHELL_CONTROL_NAMES: &[&str] = &[
    "BASH_ALIASES",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_ARGV0",
    "BASH_CMDS",
    "BASH_COMMAND",
    "BASH_COMPAT",
    "BASH_ENV",
    "BASH_LINENO",
    "BASH_LOADABLES_PATH",
    "BASH_REMATCH",
    "BASH_SOURCE",
    "BASH_XTRACEFD",
    "BASHOPTS",
    "BASHPID",
    "CDPATH",
    "DIRSTACK",
    "ENV",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "FUNCNEST",
    "GLOBIGNORE",
    "GLOBSORT",
    "HISTCMD",
    "HOME",
    "IFS",
    "LINENO",
    "MAIL",
    "MAILPATH",
    "OLDPWD",
    "OPTARG",
    "OPTIND",
    "PIPESTATUS",
    "POSIXLY_CORRECT",
    "PPID",
    "PROMPT_COMMAND",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PWD",
    "RANDOM",
    "SHELLOPTS",
    "SRANDOM",
    "UID",
    "histchars",
];

impl Checker<'_> {
    fn protected_local_write(&self, name: &str, case_sensitive: bool) -> bool {
        requires_checked_value(name)
            || SHELL_CONTROL_NAMES.contains(&name)
            || self.launch_names.is_none_or(|names| names.contains(name))
                && aft_base::bash_env::is_code_bearing_shell_name(name, case_sensitive)
    }
}

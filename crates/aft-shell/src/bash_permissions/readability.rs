//! Only shell syntax the permission scanner can account for is readable.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use tree_sitter::Node;

mod commands;
mod lines;
mod numbers;
mod words;
use super::{executable_case::ExecutableNames, indirect::ShellSyntax, scan_report};
use commands::{Assignment, CommandCheck};
pub(super) use numbers::integer;
pub(super) use words::{bare_comparison_word, locale_quote};
use words::{children, fields, fixed, name, text};

#[derive(Default)]
pub(super) struct Readable {
    heads: HashMap<usize, String>,
    delegated: HashMap<usize, Vec<super::indirect::Script>>,
    code_files: HashMap<usize, Vec<super::indirect::CodeFile>>,
    cwd_effects: HashSet<usize>,
    changes_cwd: bool,
    may_change_exports: bool,
    pub(super) argv_needs_permission: bool,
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

    /// Whether any command in the line, at any depth, may change this
    /// shell's directory (`cd`, `pushd`, `popd`, `source`, a trap, the
    /// `command` builtin) or runs code the scan delegates. Calls of the
    /// line's own functions are not counted; their bodies are scanned.
    pub(super) fn changes_cwd(&self) -> bool {
        self.changes_cwd
    }

    /// A trap handler installed for a signal other than EXIT can run between
    /// any two commands, and it may change directory there. No path in the
    /// line can then be resolved against a working directory the scanner tracked.
    pub(super) fn signal_trap(&self) -> bool {
        self.signal_trap
    }
}

struct Checker<'a> {
    source: &'a str,
    syntax: ShellSyntax,
    input_tail: bool,
    names: ExecutableNames,
    launch_names: Option<&'a HashSet<String>>,
    check_local_paths: bool,
    functions: HashSet<&'a str>,
    may_change_cwd: bool,
    readable: Readable,
    check_escape_argv: bool,
}

/// Whether the parse's word boundaries can be used even if a later command
/// or shell construct cannot be modeled.
pub(super) fn trusted_boundaries(root: Node<'_>, source: &str, syntax: ShellSyntax) -> bool {
    // The Bash grammar does not model zsh, whether it runs the line or a payload.
    if syntax == ShellSyntax::Zsh {
        scan_report::note(scan_report::Reason::StartsOtherShell, None);
        return false;
    }
    scan_report::parsed(boundaries_match(root, source, syntax).then_some(())).is_some()
}

fn boundaries_match(root: Node<'_>, source: &str, syntax: ShellSyntax) -> bool {
    if source.bytes().any(|b| matches!(b, b'\0' | b'\r' | 11 | 12)) {
        return false;
    }
    if syntax == ShellSyntax::Posix && has_posix_divergence(root) {
        return false;
    }
    if syntax == ShellSyntax::Bun && !bun_simple_commands(root, source) {
        return false;
    }
    // No command owns the words after the target, so no argv shows them.
    if super::redirect_args::orphaned(root) {
        return false;
    }
    // Commands in a function definition's redirect words run at each call,
    // in the directory of that moment, which the scan does not resolve them
    // in.
    if super::redirect_args::function_redirects(root)
        .into_iter()
        .any(super::redirect_args::runs_commands)
    {
        return false;
    }
    // A newline the grammar reads differently from bash can hide commands.
    !lines::joins_lines(root, source)
}

pub(super) fn check(
    root: Node<'_>,
    source: &str,
    input_tail: bool,
    syntax: ShellSyntax,
    names: ExecutableNames,
    launch_names: Option<&HashSet<String>>,
    check_local_paths: bool,
) -> Option<Readable> {
    let classify = |launch_names: Option<&HashSet<String>>| {
        scan_report::begin_check();
        let mut checker = Checker {
            source,
            syntax,
            input_tail,
            names,
            launch_names,
            check_local_paths,
            functions: HashSet::new(),
            may_change_cwd: false,
            readable: Readable::default(),
            check_escape_argv: cfg!(unix) && super::scan::escape_arguments::active(),
        };
        checker.gather(root);
        checker.statement(root, false)?;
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

/// Interpret one command to recover literal paths, without assuming anything
/// about inherited exports or the current directory.
pub(super) fn check_command_for_path_recovery<'a>(
    node: Node<'_>,
    source: &'a str,
    input_tail: bool,
    syntax: ShellSyntax,
    names: ExecutableNames,
    functions: HashSet<&'a str>,
    local: bool,
) -> Option<Readable> {
    let mut checker = Checker {
        source,
        syntax,
        input_tail,
        names,
        launch_names: None,
        check_local_paths: true,
        functions,
        may_change_cwd: false,
        readable: Readable::default(),
        check_escape_argv: false,
    };
    checker.command(node, local, CommandCheck::RecoverPaths)?;
    Some(checker.readable)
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
    // dash has none of the bash operators &>, &>>, |& and <<<: it reads
    // `cmd &>/dev/null git push` as `cmd &` followed by a command that runs
    // `git push`, and refuses the others as syntax errors.
    matches!(node.kind(), "ansi_c_string" | "c_style_for_statement")
        || (node.kind() == "compound_statement" && node.child(0).is_some_and(|n| n.kind() == "(("))
        || (node.kind() == "test_command" && node.child(0).is_some_and(|n| n.kind() == "[["))
        || children(node).any(|n| !n.is_named() && matches!(n.kind(), "&>" | "&>>" | "|&" | "<<<"))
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
        for child in children(node).filter(Node::is_named) {
            self.gather(child);
        }
    }

    fn statement(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        scan_report::checkpoint();
        self.check_statement(node, local)
            .or_else(|| scan_report::cannot_read(node, self.source))
    }

    fn check_statement(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if node.is_error() || node.is_missing() {
            return None;
        }
        match node.kind() {
            "program" | "do_group" | "else_clause" => self.sequence(node, local),
            "compound_statement" if node.child(0)?.kind() == "((" => self.arithmetic(node, local),
            "compound_statement" => self.sequence(node, local),
            "subshell" | "command_substitution" | "process_substitution" => {
                self.sequence(node, local)
            }
            "negated_command" | "pipeline" => {
                for child in children(node) {
                    match child.kind() {
                        "!" | "|" | "|&" => {}
                        _ if child.is_named() => self.statement(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "list" => {
                for child in children(node) {
                    match child.kind() {
                        "&&" | "||" => {}
                        _ if child.is_named() => self.statement(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "if_statement" | "elif_clause" => self.branch(node, local),
            "case_statement" => self.case(node, local),
            "for_statement" | "while_statement" | "c_style_for_statement" => {
                self.loop_statement(node, local)
            }
            "function_definition" => {
                let head = node.child_by_field_name("name")?;
                let body = node.child_by_field_name("body")?;
                name(text(head, self.source)).then_some(())?;
                for child in children(node) {
                    match child.kind() {
                        "function" | "(" | ")" => {}
                        _ if child == head => {}
                        _ if child == body => self.statement(child, true)?,
                        "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                            self.redirect(child, true)?;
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
                        self.statement(child, local)?;
                    } else {
                        self.redirect(child, local)?;
                    }
                }
                Some(())
            }
            "command" => self.command(node, local, CommandCheck::Full),
            "declaration_command" => self.declaration(node, local),
            "unset_command" => self.unset(children(node).filter(Node::is_named)),
            "variable_assignment" => self.assignment(node, Assignment::Local, local),
            "variable_assignments" => {
                for child in children(node) {
                    self.assignment(child, Assignment::Local, local)?;
                }
                Some(())
            }
            "test_command" => self.test(node, local),
            "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                self.redirect(node, local)
            }
            "comment" => Some(()),
            _ => None,
        }
    }

    fn sequence(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        for child in children(node) {
            match child.kind() {
                ";" | "&" | "{" | "}" | "(" | ")" | "$(" | "`" | "<(" | ">(" | "do" | "done"
                | "else" => {}
                _ if child.is_named() => self.statement(child, local)?,
                _ => return None,
            }
        }
        Some(())
    }

    fn branch(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        let mut then = false;
        let mut alternatives = Vec::new();
        for child in children(node) {
            match child.kind() {
                "if" | "elif" | "fi" | ";" => {}
                "then" => then = true,
                "elif_clause" | "else_clause" => alternatives.push(child),
                _ if child.is_named() => self.statement(child, local)?,
                _ => return None,
            }
        }
        then.then_some(())?;
        for child in alternatives {
            self.statement(child, local)?;
        }
        Some(())
    }

    fn case(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        let value = node.child_by_field_name("value")?;
        self.word(value, local)?;
        for child in children(node) {
            if child == value {
                continue;
            }
            match child.kind() {
                "case" | "in" | "esac" => {}
                "case_item" => {
                    let mut body = false;
                    for part in children(child) {
                        match part.kind() {
                            ")" => body = true,
                            "(" | "|" | ";" | ";;" => {}
                            _ if part.is_named() && body => self.statement(part, local)?,
                            _ if part.is_named() => self.word(part, local)?,
                            _ => return None,
                        }
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn loop_statement(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        let body = node.child_by_field_name("body")?;
        let variable = node.child_by_field_name("variable");
        if let Some(variable) = variable.map(|node| text(node, self.source)) {
            if !name(variable) || self.protected_local_write(variable, false) {
                return None;
            }
        }
        let values = fields(node, "value");
        match node.kind() {
            "for_statement" if children(node).any(|n| n.kind() == "in") => {
                for child in children(node) {
                    match child.kind() {
                        "for" | "in" | ";" => {}
                        "variable_name" if variable == Some(child) => {}
                        _ if child == body => self.statement(child, local)?,
                        _ if values.contains(&child) => self.word(child, local)?,
                        _ => return None,
                    }
                }
            }
            "while_statement" => {
                for child in children(node) {
                    match child.kind() {
                        "while" | "until" | ";" => {}
                        _ if child.is_named() => self.statement(child, local)?,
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
                        _ if child == body => self.statement(child, local)?,
                        _ if Some(child) == initializer
                            && child.kind() == "variable_assignment" =>
                        {
                            self.assignment(child, Assignment::Local, local)?;
                            self.number(child.child_by_field_name("value")?, local)?;
                        }
                        _ if [initializer, condition, update].contains(&Some(child)) => {
                            self.number(child, local)?;
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }
}

/// Whether setting `name` in the environment of a command, by a prefix
/// assignment, `export` or a launcher such as `env`, makes the line
/// unreadable. When programs ignore the letter case of environment names, a
/// name is judged by its uppercase spelling: `editor` is then `EDITOR`, and
/// the rule that a lowercase name is an inert shell variable no longer holds.
pub(super) fn protected_assignment(name: &str, environment_ignores_case: bool) -> bool {
    let environment_name = if environment_ignores_case {
        std::borrow::Cow::Owned(name.to_ascii_uppercase())
    } else {
        std::borrow::Cow::Borrowed(name)
    };
    requires_checked_value(name)
        || SHELL_CONTROL_NAMES.contains(&name)
        || aft_base::bash_env::is_code_bearing_shell_name(&environment_name, false)
}

pub(super) fn escape_can_read_env_assignment(name: &str) -> bool {
    // Unknown launcher settings may carry code even when their value is
    // literal. Only these data settings can defer to ordinary permission.
    matches!(
        name,
        "PYTHONPYCACHEPREFIX" | "GEM_PATH" | "JAVA_HOME" | "GOROOT" | "CMAKE_BUILD_TYPE"
    ) && !aft_base::bash_env::is_blocked_request_env_key(name)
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

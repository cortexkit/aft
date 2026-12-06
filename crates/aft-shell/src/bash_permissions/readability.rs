//! Only shell syntax the permission scanner can account for is readable.

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

mod commands;
mod numbers;
mod words;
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
}

impl Readable {
    pub(super) fn head(&self, node: Node<'_>) -> Option<&str> {
        self.heads.get(&node.id()).map(String::as_str)
    }

    pub(super) fn delegated(&self, node: Node<'_>) -> &[super::indirect::Script] {
        self.delegated.get(&node.id()).map_or(&[], Vec::as_slice)
    }
}

struct Checker<'a> {
    source: &'a str,
    input_tail: bool,
    functions: HashSet<&'a str>,
    unstable: HashSet<String>,
    readable: Readable,
}

pub(super) fn check(root: Node<'_>, source: &str, input_tail: bool) -> Option<Readable> {
    if source.bytes().any(|b| matches!(b, b'\0' | b'\r' | 11 | 12)) {
        return None;
    }
    let mut checker = Checker {
        source,
        input_tail,
        functions: HashSet::new(),
        unstable: HashSet::new(),
        readable: Readable::default(),
    };
    checker.gather(root);
    checker.statement(root, &mut State::default(), false)?;
    Some(checker.readable)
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
            "variable_assignment" => self.assignment(node, state, false, true, local),
            "variable_assignments" => {
                for child in children(node) {
                    self.assignment(child, state, false, true, local)?;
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
            if !name(variable) || protected_assignment(variable) {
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
                            if integer_loop {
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
                            self.assignment(child, &mut inside, false, true, local)?;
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
    protected_name(name, false)
}

fn protected_read_destination(name: &str) -> bool {
    // The read builtin uses Bash's variable names and doesn't export them.
    protected_name(name, true)
}

fn protected_name(name: &str, case_sensitive: bool) -> bool {
    // Reuse the loader and interpreter hooks blocked in tool-call environment maps.
    // Shell text may still set PATH to select which copy of a command to use.
    let preexec = if case_sensitive {
        aft_base::bash_env::is_preexec_hijack_shell_name(name)
    } else {
        aft_base::bash_env::is_preexec_hijack_env_key(name)
    };
    let matches = |value: &str, blocked: &str| {
        value == blocked || !case_sensitive && value.eq_ignore_ascii_case(blocked)
    };
    preexec
        || ["GIT_CONFIG", "GIT_SSH"].into_iter().any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|start| matches(start, prefix))
        })
        || [
            // Shell state, startup files, and interpreter selection.
            "PS1",
            "PS2",
            "PS3",
            "BASH_ALIASES",
            "BASH_CMDS",
            "GLOBIGNORE",
            "ZDOTDIR",
            "SHELL",
            "COMSPEC",
            // Git configuration and helper programs, plus common pager,
            // editor, and credential hooks used outside Git as well.
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_EXEC_PATH",
            "GIT_EXTERNAL_DIFF",
            "GIT_EDITOR",
            "GIT_SEQUENCE_EDITOR",
            "GIT_PAGER",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "SSH_SK_PROVIDER",
            "SUDO_ASKPASS",
            "GIT_PROXY_COMMAND",
            "PAGER",
            "EDITOR",
            "VISUAL",
            "MANPAGER",
            "SYSTEMD_PAGER",
            "LESSOPEN",
            "LESSCLOSE",
            // Startup hooks and wrappers used by developer tooling.
            "NODE_PATH",
            "PYTHONUSERBASE",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
        ]
        .into_iter()
        .any(|blocked| matches(name, blocked))
}

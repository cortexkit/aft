use super::words::simple_name;
use super::{children, fields, fixed, name, text, Checker, State, Value};
use tree_sitter::Node;

pub(in super::super) fn integer(raw: &str) -> bool {
    let raw = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some((base, digits)) = raw.split_once('#') {
        let Ok(base) = base.parse::<u8>() else {
            return false;
        };
        return (2..=64).contains(&base)
            && !digits.is_empty()
            && digits.bytes().all(|b| {
                let digit = match b {
                    b'0'..=b'9' => b - b'0',
                    b'a'..=b'z' => b - b'a' + 10,
                    b'A'..=b'Z' => b - b'A' + if base <= 36 { 10 } else { 36 },
                    b'@' => 62,
                    b'_' => 63,
                    _ => 255,
                };
                digit < base
            });
    }
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() && (!raw.starts_with('0') || b < b'8'))
}

// Bash 3.2 and 5.2 maintain these variables unless unset or shadowed.
// UID/EUID can retain non-numeric inherited values in both versions.
fn shell_integer(var: &str) -> bool {
    matches!(var, "SECONDS" | "RANDOM" | "LINENO" | "PPID")
}

fn numeric_special(raw: &str) -> bool {
    matches!(
        raw,
        "$?" | "$$" | "$!" | "$#" | "${?}" | "${$}" | "${!}" | "${#}"
    ) || raw
        .strip_prefix("${#")
        .and_then(|raw| raw.strip_suffix('}'))
        .is_some_and(name)
}

impl Checker<'_> {
    pub(super) fn arithmetic(
        &mut self,
        node: Node<'_>,
        state: &mut State,
        local: bool,
    ) -> Option<()> {
        if node
            .child(0)
            .is_none_or(|n| !matches!(n.kind(), "$((" | "(("))
        {
            return None;
        }
        self.number(node, state, local)
    }

    fn known_integer(&self, var: &str, state: &State) -> bool {
        if shell_integer(var) && !self.unstable.contains(var) {
            self.used_special.set(true);
            return true;
        }
        let known = !super::shell_written(var)
            && state.values.get(var).is_some_and(|value| match value {
                Value::Integer => true,
                Value::Literal(value) => integer(value),
            });
        if known {
            self.used_state.set(true);
        }
        known
    }

    pub(super) fn value_is_integer(&self, node: Node<'_>, state: &State) -> bool {
        let raw = text(node, self.source);
        if let Some(var) = simple_name(node, self.source) {
            return self.known_integer(var, state);
        }
        match node.kind() {
            "simple_expansion" | "expansion" => numeric_special(raw),
            "command_substitution" => self.integer_producer(node),
            "string" => {
                let mut parts = children(node).filter(Node::is_named);
                parts
                    .next()
                    .is_some_and(|part| self.value_is_integer(part, state))
                    && parts.next().is_none()
            }
            _ => false,
        }
    }

    pub(super) fn number(&mut self, node: Node<'_>, state: &mut State, local: bool) -> Option<()> {
        if node.is_error() || node.is_missing() {
            return None;
        }
        if self.value_is_integer(node, state) {
            return self.word(node, state, local);
        }
        match node.kind() {
            "word" | "number" | "variable_name" | "raw_string" | "string" | "ansi_c_string" => {
                let value = fixed(node, self.source)?;
                (integer(&value) || name(&value) && self.known_integer(&value, state)).then_some(())
            }
            "arithmetic_expansion"
            | "compound_statement"
            | "binary_expression"
            | "unary_expression"
            | "postfix_expression"
            | "ternary_expression"
            | "parenthesized_expression" => {
                let mut written = None;
                for child in children(node) {
                    match child.kind() {
                        "$((" | "((" | "))" | "(" | ")" | "+" | "-" | "*" | "/" | "%" | "**"
                        | "<<" | ">>" | "<" | "<=" | ">" | ">=" | "==" | "!=" | "&" | "^" | "|"
                        | "&&" | "||" | "!" | "~" | "?" | ":" | "," => {}
                        "++" | "--" => {
                            let lhs = node.named_child(0)?;
                            let name = text(lhs, self.source);
                            if !super::name(name)
                                || self.protected_local_write(name, false)
                                || shell_integer(name)
                            {
                                return None;
                            }
                            written = Some(name);
                        }
                        "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=" | "&=" | "^="
                        | "|=" => {
                            let lhs = node.child_by_field_name("left")?;
                            let name = text(lhs, self.source);
                            if !super::name(name)
                                || self.protected_local_write(name, false)
                                || shell_integer(name)
                            {
                                return None;
                            }
                            written = Some(name);
                        }
                        _ if child.is_named() => self.number(child, state, local)?,
                        _ => return None,
                    }
                }
                if let Some(name) = written {
                    // The computed value is still an integer, but is no longer
                    // the earlier literal that could identify a command head.
                    state.values.insert(name.to_owned(), Value::Integer);
                }
                Some(())
            }
            _ => None,
        }
    }

    fn integer_producer(&self, node: Node<'_>) -> bool {
        if self.unstable.contains("PATH") {
            return false;
        }
        let mut statements = children(node).filter(Node::is_named);
        let Some(statement) = statements.next() else {
            return false;
        };
        if statements.next().is_some() {
            return false;
        }
        let (cmd, input) = match statement.kind() {
            "command" => {
                let redirects = fields(statement, "redirect");
                if !redirects.is_empty() && (redirects.len() != 1 || !input_redirect(redirects[0]))
                {
                    return false;
                }
                (statement, !redirects.is_empty())
            }
            "redirected_statement" => {
                let Some(cmd) = statement.child_by_field_name("body") else {
                    return false;
                };
                let redirects = fields(statement, "redirect");
                if redirects.len() != 1 || !input_redirect(redirects[0]) {
                    return false;
                }
                (cmd, true)
            }
            _ => return false,
        };
        if cmd.kind() != "command" || children(cmd).any(|n| n.kind() == "variable_assignment") {
            return false;
        }
        let Some(head) = cmd
            .child_by_field_name("name")
            .and_then(|node| fixed(node, self.source))
        else {
            return false;
        };
        if self.functions.contains(head.as_str()) {
            return false;
        }
        let Some(args): Option<Vec<_>> = fields(cmd, "argument")
            .into_iter()
            .map(|node| fixed(node, self.source))
            .collect()
        else {
            return false;
        };
        match (head.as_str(), input, args.as_slice()) {
            ("date", false, [format]) => numeric_date_format(format),
            ("wc", true, [flag]) => flag == "-l",
            ("nproc", false, []) => true,
            _ => false,
        }
    }
}

fn input_redirect(node: Node<'_>) -> bool {
    node.kind() == "file_redirect"
        && node.child_by_field_name("descriptor").is_none()
        && children(node).any(|n| n.kind() == "<")
}

fn numeric_date_format(value: &str) -> bool {
    let Some(value) = value.strip_prefix('+').filter(|x| !x.is_empty()) else {
        return false;
    };
    let mut bytes = value.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%'
            || !bytes
                .next()
                .is_some_and(|x| b"CdeGgHIjklmMsSuUVwWyY".contains(&x))
        {
            return false;
        }
    }
    true
}

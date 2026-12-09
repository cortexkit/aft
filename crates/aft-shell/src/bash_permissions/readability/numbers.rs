use super::{children, fixed, text, Checker};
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

/// Special parameters that always expand to an integer, whatever the line
/// assigned: the exit status, a process id, the positional count, or a length.
fn numeric_special(raw: &str) -> bool {
    matches!(
        raw,
        "$?" | "$$" | "$!" | "$#" | "${?}" | "${$}" | "${!}" | "${#}"
    ) || raw
        .strip_prefix("${#")
        .and_then(|raw| raw.strip_suffix('}'))
        .is_some_and(super::name)
}

impl Checker<'_> {
    pub(super) fn arithmetic(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if node
            .child(0)
            .is_none_or(|n| !matches!(n.kind(), "$((" | "(("))
        {
            return None;
        }
        self.number(node, local)
    }

    /// Whether the word expands to an integer whatever the line assigned.
    /// A variable's value and a command's output are never known, so neither
    /// qualifies: a missing or hidden command can run a
    /// `command_not_found_handle` that prints anything.
    pub(super) fn value_is_integer(&self, node: Node<'_>) -> bool {
        let raw = text(node, self.source);
        match node.kind() {
            "simple_expansion" | "expansion" => numeric_special(raw),
            "string" => {
                let mut parts = children(node).filter(Node::is_named);
                parts.next().is_some_and(|part| self.value_is_integer(part))
                    && parts.next().is_none()
            }
            _ => false,
        }
    }

    /// Bash evaluates a variable named in arithmetic as an expression of its
    /// own, so only literal integers and words that always expand to one are
    /// accepted. An assignment or increment always names a variable, so it is
    /// never accepted either.
    pub(super) fn number(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if node.is_error() || node.is_missing() {
            return None;
        }
        if self.value_is_integer(node) {
            return self.word(node, local);
        }
        match node.kind() {
            "word" | "number" | "variable_name" | "raw_string" | "string" | "ansi_c_string" => {
                integer(&fixed(node, self.source)?).then_some(())
            }
            "arithmetic_expansion"
            | "compound_statement"
            | "binary_expression"
            | "unary_expression"
            | "postfix_expression"
            | "ternary_expression"
            | "parenthesized_expression" => {
                for child in children(node) {
                    match child.kind() {
                        "$((" | "((" | "))" | "(" | ")" | "+" | "-" | "*" | "/" | "%" | "**"
                        | "<<" | ">>" | "<" | "<=" | ">" | ">=" | "==" | "!=" | "&" | "^" | "|"
                        | "&&" | "||" | "!" | "~" | "?" | ":" | "," => {}
                        _ if child.is_named() => self.number(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            _ => None,
        }
    }
}

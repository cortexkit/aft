use crate::bash_parse::decode_literal_word;
use tree_sitter::Node;

#[derive(Clone)]
pub(super) struct Word {
    pub raw: String,
    literal: Option<String>,
    scalar: bool,
    pub input_placeholder: bool,
}

impl Word {
    #[cfg(any(windows, test, feature = "test-support"))]
    pub fn from_literal(value: &str) -> Self {
        Self {
            raw: value.to_owned(),
            literal: Some(value.to_owned()),
            scalar: true,
            input_placeholder: false,
        }
    }

    pub fn from_raw(raw: &str, scalar: bool) -> Self {
        let literal = if matches!(raw, "{}" | "-I{}" | "-J{}" | "--replace={}") {
            // Bash leaves an empty brace pair literal. Replacement launchers
            // can still give it a special meaning after parsing argv.
            Some(raw.to_owned())
        } else {
            decode_literal_word(raw)
        };
        Self {
            raw: raw.to_owned(),
            scalar: scalar || literal.is_some(),
            literal,
            input_placeholder: false,
        }
    }

    pub fn as_deref(&self) -> Option<&str> {
        self.literal.as_deref()
    }

    pub fn is_scalar(&self) -> bool {
        self.scalar
    }

    /// A fixed literal prefix of a one-word expansion, e.g. `NAME=` or `-n`.
    pub fn scalar_prefix(&self) -> Option<&str> {
        self.scalar.then(|| {
            self.raw
                .strip_prefix('"')
                .unwrap_or(&self.raw)
                .split(['\'', '"', '$', '`', '~', '\\', '<', '>'])
                .next()
                .unwrap_or_default()
        })
    }
}

pub(super) fn scalar_word(source: &str, node: Node<'_>) -> bool {
    let raw = text(source, node);
    match node.kind() {
        "number" | "variable_name" | "raw_string" | "ansi_c_string" | "process_substitution" => {
            true
        }
        "string" | "translated_string" => {
            let mut cursor = node.walk();
            let has_list = node
                .named_children(&mut cursor)
                .any(|child| match child.kind() {
                    "simple_expansion" => text(source, child) == "$@",
                    "expansion" => {
                        let expansion = text(source, child);
                        expansion.contains("${@")
                            || expansion.contains("$@")
                            || expansion.contains("[@]")
                            || (expansion.starts_with("${!") && expansion.ends_with("@}"))
                    }
                    _ => false,
                });
            !has_list
        }
        "word" => {
            // Tilde expansion yields one word. Check that the remainder does
            // not also contain an unquoted expansion or a glob.
            decode_literal_word(raw).is_some()
                || (raw.contains('~') && decode_literal_word(&raw.replace('~', "\\~")).is_some())
        }
        "variable_assignment" => node
            .child_by_field_name("value")
            .is_some_and(|value| scalar_word(source, value)),
        "concatenation" => {
            let mut cursor = node.walk();
            let mut end = node.start_byte();
            for child in node.named_children(&mut cursor) {
                if child.start_byte() != end || !scalar_word(source, child) {
                    return false;
                }
                end = child.end_byte();
            }
            end == node.end_byte()
        }
        _ => false,
    }
}

fn text<'source>(source: &'source str, node: Node<'_>) -> &'source str {
    node.utf8_text(source.as_bytes()).unwrap_or_default()
}

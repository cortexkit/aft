use tree_sitter::{Node, Point};

use crate::parser::node_text;
use crate::symbols::Symbol;

pub(super) struct Arguments<'a> {
    labels: Vec<&'a str>,
    closed: bool,
    canonical: bool,
}

pub(super) fn split_selector(query: &str) -> Option<(&str, Arguments<'_>)> {
    let (name, arguments) = query.split_once('(')?;
    let name = name.trim_end();
    if name.is_empty() {
        return None;
    }
    let arguments = arguments.trim_end();
    let closed = arguments.strip_suffix(')');
    let compact = closed.unwrap_or(arguments).trim_end();
    if closed.is_some() && compact.is_empty() {
        return Some((
            name,
            Arguments {
                labels: Vec::new(),
                closed: true,
                canonical: true,
            },
        ));
    }
    // Handle both canonical selectors and hybrids such as `(_ request:forRetry:)`.
    if let Some(compact) = compact.strip_suffix(':') {
        let fields = || compact.split(':');
        if let Some(labels) = fields().map(|text| external_label(text, false)).collect() {
            return Some((
                name,
                Arguments {
                    labels,
                    closed: closed.is_some(),
                    canonical: fields().all(|text| selector_label(text).is_some()),
                },
            ));
        }
    }
    let subscript = name.rsplit(['.', ':']).next() == Some("subscript");
    let (labels, closed) = declaration_labels(arguments, subscript)?;
    Some((
        name,
        Arguments {
            labels,
            closed,
            canonical: false,
        },
    ))
}

fn selector_label(text: &str) -> Option<&str> {
    let label = text.trim().trim_matches('`');
    (!label.is_empty() && label.chars().all(|ch| ch == '_' || ch.is_alphanumeric()))
        .then_some(label)
}

fn external_label(text: &str, unlabeled_default: bool) -> Option<&str> {
    let mut words = text.split_whitespace();
    let first = selector_label(words.next()?)?;
    if let Some(local) = words.next() {
        selector_label(local)?;
        return words.next().is_none().then_some(first);
    }
    Some(if unlabeled_default { "_" } else { first })
}

fn declaration_labels(arguments: &str, subscript: bool) -> Option<(Vec<&str>, bool)> {
    let mut labels = Vec::new();
    let mut field = Some(0);
    let mut groups = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut previous = '(';
    for (offset, ch) in arguments.char_indices() {
        let arrow = previous == '-';
        previous = ch;
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        // Ignore colons and commas in types and default values. Only the first
        // top-level colon of each parameter introduces an external label.
        match ch {
            '"' => quoted = true,
            '(' => groups.push(')'),
            '[' => groups.push(']'),
            '{' => groups.push('}'),
            '<' => groups.push('>'),
            ')' | ']' | '}' | '>' if groups.last() == Some(&ch) && !(ch == '>' && arrow) => {
                groups.pop();
            }
            ')' if groups.is_empty() => {
                return field
                    .is_none_or(|start| arguments[start..offset].trim().is_empty())
                    .then_some((labels, true));
            }
            ',' if groups.is_empty() => field = Some(offset + 1),
            ':' if groups.is_empty() => {
                if let Some(start) = field.take() {
                    labels.push(external_label(&arguments[start..offset], subscript)?);
                }
            }
            _ => {}
        }
    }
    // Two names already establish the external label even when the paste ends
    // before the colon, as in `(statusCode acceptableStatusCodes`.
    if let Some(partial) = field.map(|start| &arguments[start..]) {
        if partial.split_whitespace().nth(1).is_some() {
            labels.extend(external_label(partial, subscript));
        }
    }
    Some((labels, false))
}

pub(super) fn declaration<'tree>(
    root: Node<'tree>,
    source: &str,
    symbol: &Symbol,
) -> Option<Node<'tree>> {
    // The symbol's start may include attributes or docs; its end is the end
    // of the declaration node. Start on its last byte, not the next sibling.
    let row = symbol.range.end_line as usize;
    let col = symbol.range.end_col as usize;
    let end = Point::new(row, col);
    let leaf = root.descendant_for_point_range(Point::new(row, col.checked_sub(1)?), end)?;
    std::iter::successors(Some(leaf), Node::parent)
        .take_while(|node| node.end_position() == end)
        .find(|node| {
            // The grammar's `name` field on a subscript holds a type, not the
            // declaration's name; a subscript is named by its keyword.
            let name = match node.kind() {
                "subscript_declaration" => keyword(*node),
                "function_declaration" | "protocol_function_declaration" | "init_declaration" => {
                    node.child_by_field_name("name").or_else(|| keyword(*node))
                }
                _ => None,
            };
            name.is_some_and(|name| node_text(source, &name) == symbol.name)
        })
}

fn keyword(declaration: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = declaration.walk();
    let result = declaration
        .children(&mut cursor)
        .find(|node| matches!(node.kind(), "func" | "init" | "subscript"));
    result
}

impl Arguments<'_> {
    pub(super) fn allows_base_fallback(&self) -> bool {
        self.closed && !self.canonical
    }

    pub(super) fn is_empty_prefix(&self) -> bool {
        !self.closed && self.labels.is_empty()
    }

    pub(super) fn matches(&self, source: &str, declaration: Node<'_>) -> bool {
        let mut cursor = declaration.walk();
        // A subscript parameter has no argument label unless it names
        // one explicitly, so `subscript(index: Int)` is `subscript(_:)`.
        let unlabeled_default = declaration.kind() == "subscript_declaration";
        let mut parameters = declaration
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "parameter")
            .map(|param| match param.child_by_field_name("external_name") {
                Some(name) => Some(node_text(source, &name).trim_matches('`')),
                None if unlabeled_default => Some("_"),
                None => param
                    .child_by_field_name("name")
                    .map(|name| node_text(source, &name).trim_matches('`')),
            });
        self.labels
            .iter()
            .all(|label| parameters.next() == Some(Some(*label)))
            && (!self.closed || parameters.next().is_none())
    }
}

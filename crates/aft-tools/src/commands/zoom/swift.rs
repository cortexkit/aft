use tree_sitter::{Node, Point};

use crate::parser::node_text;
use crate::symbols::Symbol;

pub(super) enum Arguments<'a> {
    Labels(Vec<&'a str>),
    SignaturePrefix(&'a str),
}

pub(super) fn split_selector(query: &str) -> Option<(&str, Arguments<'_>)> {
    let (name, arguments) = query.split_once('(')?;
    let name = name.trim_end();
    if name.is_empty() {
        return None;
    }
    if let Some(closed) = arguments.strip_suffix(')') {
        if closed.trim().is_empty() {
            return Some((name, Arguments::Labels(Vec::new())));
        }
        if let Some(labels) = closed.trim_end().strip_suffix(':') {
            if let Some(labels) = labels.split(':').map(selector_label).collect() {
                return Some((name, Arguments::Labels(labels)));
            }
        }
    }
    Some((name, Arguments::SignaturePrefix(arguments)))
}

fn selector_label(text: &str) -> Option<&str> {
    let label = text.trim().trim_matches('`');
    (!label.is_empty() && label.chars().all(|ch| ch == '_' || ch.is_alphanumeric()))
        .then_some(label)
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
    pub(super) fn matches(&self, source: &str, declaration: Node<'_>) -> bool {
        let mut cursor = declaration.walk();
        match self {
            Self::Labels(labels) => {
                // A subscript parameter has no argument label unless it names
                // one explicitly, so `subscript(index: Int)` is `subscript(_:)`.
                let unlabeled_default = declaration.kind() == "subscript_declaration";
                declaration
                    .named_children(&mut cursor)
                    .filter(|node| node.kind() == "parameter")
                    .map(|param| match param.child_by_field_name("external_name") {
                        Some(name) => Some(node_text(source, &name).trim_matches('`')),
                        None if unlabeled_default => Some("_"),
                        None => param
                            .child_by_field_name("name")
                            .map(|name| node_text(source, &name).trim_matches('`')),
                    })
                    .eq(labels.iter().copied().map(Some))
            }
            Self::SignaturePrefix(prefix) => {
                // Match pasted parameter text against the declaration, not its
                // truncated outline signature or any text in the body.
                let mut children = declaration.children(&mut cursor);
                let Some(open) = children.find(|node| node.kind() == "(") else {
                    return false;
                };
                let Some(close) = children.find(|node| node.kind() == ")") else {
                    return false;
                };
                source[open.end_byte()..close.end_byte()]
                    .trim_start()
                    .starts_with(prefix.trim_start())
                    && !prefix.trim().is_empty()
            }
        }
    }
}

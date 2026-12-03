use super::{dedup_symbols, node_range_with_decorators, node_text, signature, LangId};
use crate::error::AftError;
use crate::symbols::{Symbol, SymbolKind};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Query, QueryCursor};

pub(super) const QUERY: &str = r#"
(class_declaration name: (type_identifier) @name) @def
(protocol_declaration name: (type_identifier) @name) @def
(typealias_declaration name: (type_identifier) @name) @def
(function_declaration name: (simple_identifier) @name) @def
(protocol_function_declaration name: (simple_identifier) @name) @def
(init_declaration name: "init" @name) @def
(deinit_declaration "deinit" @name) @def
(subscript_declaration "subscript" @name) @def
(property_declaration name: (pattern bound_identifier: (simple_identifier) @name)) @def
"#;

pub(super) fn extract(source: &str, root: &Node, query: &Query) -> Result<Vec<Symbol>, AftError> {
    let names = query.capture_names();
    let mut symbols = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, *root, source.as_bytes());
    while let Some(m) = matches.next() {
        let captured = |name| {
            m.captures
                .iter()
                .find(|capture| names[capture.index as usize] == name)
                .map(|capture| capture.node)
        };
        let (Some(name), Some(def)) = (captured("name"), captured("def")) else {
            continue;
        };
        let scope_chain = scope_chain(def, source);
        let kind = match def.kind() {
            "class_declaration" => type_kind(def, source),
            "protocol_declaration" => SymbolKind::Interface,
            "property_declaration" => SymbolKind::Variable,
            "typealias_declaration" => SymbolKind::TypeAlias,
            _ if scope_chain.is_empty() => SymbolKind::Function,
            _ => SymbolKind::Method,
        };
        // Zoom can still find locals by name; the outline only lists file or
        // type properties.
        let exported = kind != SymbolKind::Variable || is_file_or_type_property(def);
        symbols.push(Symbol {
            name: node_text(source, &name).to_string(),
            kind,
            range: node_range_with_decorators(&def, source, LangId::Swift),
            signature: Some(declaration_signature(def, source)),
            parent: scope_chain.last().cloned(),
            scope_chain,
            exported,
        });
    }
    dedup_symbols(&mut symbols);
    Ok(symbols)
}

fn scope_chain(node: Node, source: &str) -> Vec<String> {
    let mut chain: Vec<_> = std::iter::successors(node.parent(), |parent| parent.parent())
        .filter(|parent| matches!(parent.kind(), "class_declaration" | "protocol_declaration"))
        .filter_map(|parent| parent.child_by_field_name("name"))
        .map(|name| node_text(source, &name).to_string())
        .collect();
    chain.reverse();
    chain
}

fn type_kind(node: Node, source: &str) -> SymbolKind {
    match node
        .child_by_field_name("declaration_kind")
        .map(|kind| node_text(source, &kind))
    {
        Some("struct") => SymbolKind::Struct,
        Some("enum") => SymbolKind::Enum,
        _ => SymbolKind::Class,
    }
}

fn is_file_or_type_property(node: Node) -> bool {
    node.parent().is_some_and(|parent| {
        matches!(
            parent.kind(),
            "source_file" | "class_body" | "enum_class_body" | "protocol_body"
        )
    })
}

fn declaration_signature(def: Node, source: &str) -> String {
    let mut cursor = def.walk();
    let declaration = def
        .children(&mut cursor)
        .find(|node| !matches!(node.kind(), "modifiers" | "comment" | "multiline_comment"))
        .unwrap_or(def);
    let row = declaration.start_position().row;
    let mut start = declaration.start_byte();

    // Keep modifiers on the declaration line, not standalone attributes.
    // The full symbol range still includes those attributes for source reads.
    if let Some(modifiers) = def.child(0).filter(|child| child.kind() == "modifiers") {
        let mut cursor = modifiers.walk();
        let first = modifiers
            .children(&mut cursor)
            .find(|node| node.start_position().row == row);
        if let Some(first) = first {
            start = first.start_byte();
        }
    }
    signature::bounded_parts([signature::first_line(&source[start..def.end_byte()])])
}

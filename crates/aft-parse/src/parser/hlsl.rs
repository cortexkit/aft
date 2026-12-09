use std::time::Duration;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Query, QueryCursor};

use super::{node_text, push_captured_symbol, AftError, LangId, Symbol, SymbolKind};

pub(crate) const SYMBOL_QUERY: &str = r#"
(function_definition declarator: (function_declarator declarator: (_) @name)) @function
(declaration declarator: (function_declarator declarator: (_) @name)) @function
(struct_specifier name: (_) @name body: (_)) @struct
(type_definition declarator: (_) @name) @alias
(namespace_definition name: (_) @name) @alias

(cbuffer_specifier name: (_) @name body: (_)) @struct
(cbuffer_specifier body: (field_declaration_list
  (field_declaration declarator: (_) @name) @member))

;; At file scope the inherited grammar can read a shader buffer as a C++
;; function with a non-function declarator. Match only the two buffer keywords.
((function_definition
  type: (type_identifier) @_keyword declarator: (identifier) @name
  body: (compound_statement)) @struct
 (#any-of? @_keyword "cbuffer" "tbuffer"))
((function_definition
  type: (type_identifier) @_keyword declarator: (identifier)
  body: (compound_statement (declaration declarator: (_) @name) @member))
 (#any-of? @_keyword "cbuffer" "tbuffer"))
"#;

pub(crate) fn extractor_version() -> u32 {
    1
}

pub(crate) fn parse_deadline() -> Duration {
    Duration::from_secs(30)
}

fn declarator_name(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        node = match node.kind() {
            "identifier"
            | "field_identifier"
            | "type_identifier"
            | "namespace_identifier"
            | "nested_namespace_specifier" => return Some(node),
            "qualified_identifier" => node.child_by_field_name("name")?,
            _ => node.child_by_field_name("declarator")?,
        };
    }
}

fn scope_chain(node: Node<'_>, source: &str) -> Vec<String> {
    let mut scope = Vec::new();
    let mut parent = node.parent();
    while let Some(node) = parent {
        let name = match node.kind() {
            "namespace_definition" | "struct_specifier" | "cbuffer_specifier" => {
                node.child_by_field_name("name")
            }
            "function_definition"
                if node.child_by_field_name("type").is_some_and(|kind| {
                    matches!(node_text(source, &kind), "cbuffer" | "tbuffer")
                }) =>
            {
                node.child_by_field_name("declarator")
                    .filter(|n| n.kind() == "identifier")
            }
            _ => None,
        };
        if let Some(name) = name {
            scope.push(node_text(source, &name).to_string());
        }
        parent = node.parent();
    }
    scope.reverse();
    scope
}

pub(super) fn symbols(source: &str, root: Node<'_>) -> Result<Vec<Symbol>, AftError> {
    let query =
        Query::new(&root.language(), SYMBOL_QUERY).map_err(|error| AftError::ParseError {
            message: format!("query compile error for Hlsl: {error}"),
        })?;
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, root, source.as_bytes());
    let mut symbols = Vec::new();
    while let Some(matched) = matches.next() {
        let mut name = None;
        let mut def = None;
        for capture in matched.captures {
            let kind = match query.capture_names()[capture.index as usize] {
                "function" => SymbolKind::Function,
                "struct" => SymbolKind::Struct,
                "alias" => SymbolKind::TypeAlias,
                "member" => SymbolKind::Variable,
                "name" => {
                    name = declarator_name(capture.node);
                    continue;
                }
                _ => continue,
            };
            def = Some((capture.node, kind));
        }
        if let (Some(name), Some((node, kind))) = (name, def) {
            push_captured_symbol(
                &mut symbols,
                source,
                LangId::Hlsl,
                name,
                node,
                kind,
                scope_chain(node, source),
                false,
            );
        }
    }
    Ok(symbols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hlsl_uses_the_downloaded_extractor_and_cpp_call_node() {
        assert_eq!(
            crate::grammar::extractor_language("hlsl"),
            Some(LangId::Hlsl)
        );
        assert_eq!(crate::grammar::extractor_name(LangId::Hlsl), Some("hlsl"));
        for extension in ["hlsl", "hlsli"] {
            assert_eq!(
                crate::lang_id::native_language_by_extension(extension),
                None
            );
        }
        assert_eq!(
            crate::calls::call_node_kinds(LangId::Hlsl),
            &["call_expression"]
        );
    }
}

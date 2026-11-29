//! The declaration subset of Rust macro expansion that needs no substitution.

use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

use super::join::{dispatch::TypeHint, BlobSymbol};

#[derive(PartialEq, Eq)]
struct Item {
    kind: &'static str,
    visibility: String,
}

fn text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    &source[node.byte_range()]
}

fn attribute_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() != "attribute_item" {
        return None;
    }
    node.named_child(0)?
        .named_child(0)
        .map(|name| text(source, name))
}

fn template_items<'a>(template: Node<'_>, source: &'a str) -> BTreeMap<&'a str, Item> {
    // Only inspect tokens at the template's outer level. Matcher variables,
    // repetitions inside a type's fields, and nested token trees need no parse.
    let mut cursor = template.walk();
    let tokens = template
        .children(&mut cursor)
        .filter(|n| !matches!(n.kind(), "line_comment" | "block_comment"))
        .collect::<Vec<_>>();
    let mut items = BTreeMap::new();
    let mut duplicates = std::collections::BTreeSet::new();
    for (i, pair) in tokens.windows(2).enumerate() {
        let kind = match pair[0].kind() {
            "struct" => "struct",
            "enum" => "enum",
            "union" => "union",
            _ if text(source, pair[0]) == "union" => "union",
            _ => continue,
        };
        if pair[1].kind() != "identifier" {
            continue;
        }
        let mut before = i;
        let mut visibility = "";
        if before >= 2
            && tokens[before - 2].kind() == "pub"
            && text(source, tokens[before - 1]).starts_with('(')
        {
            visibility = text(source, tokens[before - 1]);
            before -= 2;
        } else if before >= 1 && tokens[before - 1].kind() == "pub" {
            visibility = "pub";
            before -= 1;
        }
        if visibility.contains('$') {
            continue;
        }
        let mut conditional = false;
        while before >= 2
            && tokens[before - 2].kind() == "#"
            && tokens[before - 1].kind() == "token_tree"
        {
            let attribute = tokens[before - 1];
            conditional |= attribute.named_child(0).is_some_and(|name| {
                matches!(text(source, name), "cfg" | "cfg_attr") || name.kind() == "metavariable"
            });
            before -= 2;
        }
        if conditional
            || before.checked_sub(1).is_some_and(|previous| {
                matches!(tokens[previous].kind(), "metavariable" | "token_repetition")
            })
        {
            continue;
        }
        let name = text(source, pair[1]);
        let visibility = if visibility.starts_with('(') {
            format!("pub{}", visibility.split_whitespace().collect::<String>())
        } else {
            visibility.to_string()
        };
        if items.insert(name, Item { kind, visibility }).is_some() {
            duplicates.insert(name);
        }
    }
    items.retain(|name, _| !duplicates.contains(name));
    items
}

fn definition<'a>(node: Node<'_>, source: &'a str) -> Option<BTreeMap<&'a str, Item>> {
    let mut cursor = node.walk();
    let mut rules = node
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "macro_rule");
    let first = rules.next()?.child_by_field_name("right")?;
    let mut items = template_items(first, source);
    for rule in rules {
        let rule_items = template_items(rule.child_by_field_name("right")?, source);
        items.retain(|name, item| rule_items.get(name) == Some(item));
    }
    Some(items)
}

pub(super) struct Declaration<'tree> {
    pub invocation: Node<'tree>,
    pub symbol: BlobSymbol,
    pub ty: TypeHint,
    pub visibility: String,
}

/// Only bare invocations of an earlier textual definition can contribute
/// declarations. Inline modules inherit the definitions visible at their own
/// declaration; definitions and shadowing inside them do not leak back out.
pub(super) fn declarations<'tree>(source: &str, root: Node<'tree>) -> Vec<Declaration<'tree>> {
    struct Scope<'tree, 'source> {
        cursor: tree_sitter::TreeCursor<'tree>,
        definitions: HashMap<&'source str, BTreeMap<&'source str, Item>>,
        conditional: bool,
        macro_use: bool,
        opaque: bool,
    }
    let mut cursor = root.walk();
    if !cursor.goto_first_child() {
        return Vec::new();
    }
    let mut scopes = vec![Scope {
        cursor,
        definitions: HashMap::new(),
        conditional: false,
        macro_use: false,
        opaque: false,
    }];
    let mut modules = Vec::new();
    let mut result = Vec::new();
    while let Some(scope) = scopes.last_mut() {
        let node = scope.cursor.node();
        let conditional = scope.conditional;
        let macro_use = scope.macro_use;
        if !matches!(
            node.kind(),
            "line_comment" | "block_comment" | "attribute_item"
        ) {
            scope.conditional = false;
            scope.macro_use = false;
        } else {
            let attribute = attribute_name(node, source);
            scope.conditional |= matches!(attribute, Some("cfg" | "cfg_attr"));
            scope.macro_use |= attribute == Some("macro_use");
        }
        let child = match node.kind() {
            "macro_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    // A definition with no supported items still shadows an earlier one.
                    let items = (!conditional && !node.has_error())
                        .then(|| definition(node, source))
                        .flatten()
                        .unwrap_or_default();
                    scope.definitions.insert(text(source, name), items);
                }
                None
            }
            "mod_item" if macro_use => {
                // The module can introduce textual macro definitions that
                // shadow any of the ones visible before its declaration.
                scope.definitions.clear();
                scope.opaque = true;
                None
            }
            "mod_item" => node
                .child_by_field_name("name")
                .zip(node.child_by_field_name("body")),
            "macro_invocation" | "expression_statement" if !conditional => {
                let invocation = if node.kind() == "macro_invocation" {
                    Some(node)
                } else {
                    node.named_child(0)
                        .filter(|n| n.kind() == "macro_invocation")
                };
                if let Some((invocation, name)) = invocation.and_then(|invocation| {
                    let name = invocation.child_by_field_name("macro")?;
                    (name.kind() == "identifier" && !invocation.has_error())
                        .then_some((invocation, name))
                }) {
                    if let Some(items) = scopes
                        .iter()
                        .rev()
                        .find_map(|scope| {
                            scope
                                .definitions
                                .get(text(source, name))
                                .map(Some)
                                .or_else(|| scope.opaque.then_some(None))
                        })
                        .flatten()
                    {
                        for (&name, item) in items {
                            let scoped_name = if modules.is_empty() {
                                name.to_string()
                            } else {
                                format!("{}::{name}", modules.join("::"))
                            };
                            let kind = if item.kind == "union" {
                                "struct"
                            } else {
                                item.kind
                            };
                            let start = invocation.start_position();
                            let end = invocation.end_position();
                            result.push(Declaration {
                                invocation,
                                visibility: item.visibility.clone(),
                                symbol: BlobSymbol {
                                    ordinal: 0,
                                    name: name.into(),
                                    scoped_name: scoped_name.clone(),
                                    kind: kind.into(),
                                    exported: !item.visibility.is_empty(),
                                    is_default_export: false,
                                    is_test: None,
                                    program_start: false,
                                    entry_attribute: None,
                                    start_line: start.row as u32 + 1,
                                    start_col: start.column as u32,
                                    end_line: end.row as u32 + 1,
                                    end_col: end.column as u32,
                                    signature: None,
                                },
                                ty: TypeHint {
                                    name: scoped_name,
                                    bases: Vec::new(),
                                    interface: false,
                                    closed: false,
                                },
                            });
                        }
                    }
                }
                None
            }
            _ => None,
        };
        if let Some((name, body)) = child {
            let mut cursor = body.walk();
            if cursor.goto_first_child() {
                modules.push(text(source, name));
                scopes.push(Scope {
                    cursor,
                    definitions: HashMap::new(),
                    conditional: false,
                    macro_use: false,
                    opaque: false,
                });
                continue;
            }
        }
        while scopes
            .last_mut()
            .is_some_and(|scope| !scope.cursor.goto_next_sibling())
        {
            scopes.pop();
            modules.pop();
        }
    }
    result
}

#[cfg(test)]
mod callgraph_tests {
    use crate::callgraph_store::join::CallgraphBlob;

    #[test]
    fn literal_types_belong_to_the_invocation_and_its_module() {
        let source = "macro_rules! make {\n\
            ($($f:ident),*) => { pub(crate) struct Core { $($f: u8),* } pub enum Extra<T> { V(T) } };\n\
            () => { pub(crate) struct Core; pub enum Extra<T> { V(T) } };\n\
            }\n\
            mod generated { make!(field); }\n\
            mod shadow { macro_rules! make { ($n:ident) => { struct $n; } } make!(Core); }\n\
            fn function() { make!(field); }";
        let CallgraphBlob::Parse(parse) = CallgraphBlob::extract(source, "rust", "test").unwrap()
        else {
            panic!("expected Rust parse");
        };
        let types = parse
            .dispatch
            .types
            .iter()
            .map(|ty| ty.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(types, ["generated::Core", "generated::Extra"]);
        for expected in types {
            let symbol = parse
                .symbols
                .iter()
                .find(|symbol| symbol.scoped_name == expected)
                .unwrap();
            assert!(symbol.exported);
            assert_eq!(symbol.start_line, 5);
            assert_eq!(
                parse.ast_nodes[symbol.ordinal as usize].kind,
                "macro_invocation"
            );
        }
    }
}

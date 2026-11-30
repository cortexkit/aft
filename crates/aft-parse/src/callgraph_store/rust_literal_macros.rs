//! The declaration subset of Rust macro expansion that needs no substitution.

use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

#[derive(PartialEq, Eq)]
struct Item {
    kind: &'static str,
    visibility: String,
}

fn text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    &source[node.byte_range()]
}

pub(super) fn attribute_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if !matches!(node.kind(), "attribute_item" | "inner_attribute_item") {
        return None;
    }
    node.named_child(0)?
        .named_child(0)
        .map(|name| text(source, name))
}

pub(super) fn is_cfg(node: Node<'_>, source: &str) -> bool {
    matches!(attribute_name(node, source), Some("cfg" | "cfg_attr"))
}

pub(super) fn inner_cfg(body: Node<'_>, source: &str) -> bool {
    body.named_children(&mut body.walk())
        .any(|node| node.kind() == "inner_attribute_item" && is_cfg(node, source))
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

pub(super) struct Declaration {
    pub module: String,
    pub name: String,
    pub visibility: String,
}

/// Only bare invocations of an earlier textual definition can contribute
/// declarations. Inline modules inherit the definitions visible at their own
/// declaration; definitions and shadowing inside them do not leak back out.
pub(super) fn declarations(source: &str, root: Node<'_>) -> Vec<Declaration> {
    struct Scope<'tree, 'source> {
        cursor: tree_sitter::TreeCursor<'tree>,
        definitions: HashMap<&'source str, Option<BTreeMap<&'source str, Item>>>,
        conditional: bool,
        macro_use: bool,
        opaque: bool,
    }
    let mut cursor = root.walk();
    if inner_cfg(root, source) || !cursor.goto_first_child() {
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
                    // An uncertain definition blocks the name rather than
                    // letting a later invocation use an earlier definition.
                    let items = (!conditional && !node.has_error())
                        .then(|| definition(node, source))
                        .flatten();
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
            "mod_item" if !conditional => node
                .child_by_field_name("name")
                .zip(node.child_by_field_name("body"))
                .filter(|(_, body)| !inner_cfg(*body, source)),
            "macro_invocation" | "expression_statement" if !conditional => {
                let invocation = if node.kind() == "macro_invocation" {
                    Some(node)
                } else {
                    node.named_child(0)
                        .filter(|n| n.kind() == "macro_invocation")
                };
                if let Some(name) = invocation.and_then(|invocation| {
                    let name = invocation.child_by_field_name("macro")?;
                    (name.kind() == "identifier" && !invocation.has_error()).then_some(name)
                }) {
                    if let Some(items) = scopes
                        .iter()
                        .rev()
                        .find_map(|scope| {
                            scope
                                .definitions
                                .get(text(source, name))
                                .map(Option::as_ref)
                                .or_else(|| scope.opaque.then_some(None))
                        })
                        .flatten()
                    {
                        for (&name, item) in items {
                            result.push(Declaration {
                                module: modules.join("::"),
                                name: name.to_string(),
                                visibility: item.visibility.clone(),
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
        let scopes = parse.rust_scopes.unwrap();
        for name in ["Core", "Extra"] {
            let expected = format!("generated::{name}");
            assert!(scopes.name("generated", name).is_some());
            assert!(scopes.name("shadow", name).is_none());
            assert!(scopes.name("", name).is_none());
            assert!(!parse
                .symbols
                .iter()
                .any(|symbol| symbol.scoped_name == expected));
            assert!(!parse.exported_symbols.contains(&expected));
            assert!(!parse.dispatch.types.iter().any(|ty| ty.name == expected));
        }
    }

    #[test]
    fn conditional_macro_sites_do_not_contribute_literal_bindings() {
        let source = "macro_rules! make { ($f:ident) => { pub struct Phantom { $f: u8 } }; }
            #[cfg(any())] mod generated { make!(field); }
            #[cfg_attr(all(), cfg(any()))] make!(field);
            mod present { make!(field); }
            #[cfg(any())] macro_rules! make { ($f:ident) => { pub struct Other { $f: u8 } }; }
            mod blocked { make!(field); }";
        let CallgraphBlob::Parse(parse) = CallgraphBlob::extract(source, "rust", "test").unwrap()
        else {
            panic!("expected Rust parse")
        };
        let scopes = parse.rust_scopes.unwrap();
        assert!(scopes.name("present", "Phantom").is_some());
        for (module, name) in [
            ("generated", "Phantom"),
            ("", "Phantom"),
            ("blocked", "Phantom"),
            ("blocked", "Other"),
        ] {
            assert!(scopes.name(module, name).is_none(), "{module}::{name}");
        }
    }
}

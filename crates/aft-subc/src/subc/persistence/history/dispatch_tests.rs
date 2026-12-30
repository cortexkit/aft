use super::{is_history_read, is_unrelated};
use std::collections::BTreeSet;
use std::sync::LazyLock;
use tree_sitter::Node;

// Read at run time: this crate must not have a source file of the facade above
// it among its build inputs, which `include_str!` would add.
static SOURCE: LazyLock<String> = LazyLock::new(|| {
    let facade =
        std::path::Path::new(crate::test_support::manifest_dir()).join("../aft/src/dispatch.rs");
    std::fs::read_to_string(facade).expect("read the facade's dispatcher")
});

// The runtime fences unknown commands. Test the dispatcher against an explicit
// list so a new command cannot silently inherit that fallback.
const WRITERS: &[&str] = &[
    "apply_patch",
    "ast_replace",
    "batch",
    "checkpoint",
    "delete_file",
    "edit_match",
    "edit_symbol",
    "extract_function",
    "hashline_edit",
    "inline_symbol",
    "lsp_rename",
    "move_file",
    "move_symbol",
    "restore_checkpoint",
    "safety_purge",
    "snapshot",
    "undo",
    "write",
];

fn text(node: Node<'_>) -> &str {
    &SOURCE[node.byte_range()]
}

fn collect_commands(pattern: Node<'_>, names: &mut BTreeSet<String>) {
    if text(pattern) == "_" {
        return;
    }
    match pattern.kind() {
        "match_pattern" => {
            // The first child is the pattern; the optional guard is not a name.
            collect_commands(pattern.child(0).unwrap(), names);
        }
        "or_pattern" => {
            let mut cursor = pattern.walk();
            for name in pattern.named_children(&mut cursor) {
                collect_commands(name, names);
            }
        }
        "string_literal" => {
            names.insert(serde_json::from_str(text(pattern)).unwrap());
        }
        "scoped_identifier" => {
            let name = match text(pattern) {
                "aft::commands::health_digest::HEALTH_DIGEST_OPERATION" => {
                    crate::commands::health_digest::HEALTH_DIGEST_OPERATION
                }
                "aft::commands::memory_census::MEMORY_CENSUS_OPERATION" => {
                    crate::commands::memory_census::MEMORY_CENSUS_OPERATION
                }
                constant => panic!("resolve the new dispatch constant {constant}"),
            };
            names.insert(name.to_owned());
        }
        kind => panic!("unhandled dispatch pattern {kind}: {}", text(pattern)),
    }
}

#[test]
fn agent_history_classifies_every_native_dispatch_command() {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .unwrap();
    let tree = parser.parse(SOURCE.as_str(), None).unwrap();
    let root = tree.root_node();
    let function = root
        .named_children(&mut root.walk())
        .find(|node| {
            node.kind() == "function_item"
                && node.child_by_field_name("name").map(text) == Some("dispatch_command")
        })
        .expect("native dispatch function");
    assert!(!function.has_error(), "could not parse native dispatch");
    let body = function.child_by_field_name("body").unwrap();
    let arms = body
        .named_children(&mut body.walk())
        .map(|node| {
            if node.kind() == "expression_statement" {
                node.named_child(0).expect("dispatch expression")
            } else {
                node
            }
        })
        .find(|node| {
            node.kind() == "match_expression"
                && node.child_by_field_name("value").map(text) == Some("req.command.as_str()")
        })
        .and_then(|node| node.child_by_field_name("body"))
        .expect("native command match arms");
    let mut names = BTreeSet::new();
    for arm in arms
        .named_children(&mut arms.walk())
        .filter(|node| node.kind() == "match_arm")
    {
        collect_commands(arm.child_by_field_name("pattern").unwrap(), &mut names);
    }
    assert!(names.contains("ping") && names.contains("write"));
    let unresolved: Vec<_> = names
        .iter()
        .filter(|name| {
            [
                is_unrelated(name),
                is_history_read(name),
                WRITERS.contains(&name.as_str()),
            ]
            .into_iter()
            .filter(|classified| *classified)
            .count()
                != 1
        })
        .collect();
    assert!(
        unresolved.is_empty(),
        "classify these native commands exactly once: {unresolved:?}"
    );
    for writer in WRITERS {
        assert!(
            names.contains(*writer),
            "not a native dispatch command: {writer}"
        );
    }
}

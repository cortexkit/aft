//! The functions a line defines.
//!
//! Bash runs a function body only when the function is called, in the
//! working directory of that moment, not where the function is defined. How
//! the scan follows that directory is in `super::tracked_cwd`.

use std::collections::HashSet;

use tree_sitter::Node;

/// The names of the functions the line defines, as written.
pub(super) fn names<'a>(root: Node<'_>, source: &'a str) -> HashSet<&'a str> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_definition" {
            if let Some(name) = node.child_by_field_name("name") {
                out.insert(&source[name.byte_range()]);
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    out
}

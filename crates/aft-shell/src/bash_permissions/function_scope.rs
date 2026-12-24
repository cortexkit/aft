//! The functions a line defines.
//!
//! Bash runs a function body only when the function is called, in the
//! working directory of that moment, not where the function is defined. How
//! the scan follows that directory is in `super::tracked_cwd`.

use std::collections::HashSet;

use tree_sitter::Node;

/// The names of the functions the line defines, as written.
pub(super) fn names<'a>(root: Node<'_>, source: &'a str) -> HashSet<&'a str> {
    definitions(root, source)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Each function's name and the byte at which its definition starts.
pub(super) fn definitions<'a>(root: Node<'_>, source: &'a str) -> Vec<(&'a str, usize)> {
    let mut definitions = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop().filter(|_| !super::scan_limit::expired()) {
        if node.kind() == "function_definition" {
            if let Some(name) = node.child_by_field_name("name") {
                definitions.push((&source[name.byte_range()], node.start_byte()));
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    definitions
}

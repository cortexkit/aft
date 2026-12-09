//! Directories for code inside function bodies.
//!
//! Bash runs a function body only when the function is called, in the
//! working directory of that moment, not where the function is defined. The
//! scan walks commands in source order, so it must not resolve a body's
//! paths in the directory that the commands written before the definition
//! left behind, and a `cd` inside a body must not move the directory of the
//! commands written after the definition.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

/// Function bodies the scan is inside, outermost first. Each entry keeps
/// the directory and `pushd` stack of the code around the body, restored
/// once the scan leaves it.
#[derive(Default)]
pub(super) struct FunctionScopes {
    open: Vec<Scope>,
}

struct Scope {
    function: usize,
    outer_cwd: Option<PathBuf>,
    outer_stack: Vec<Option<PathBuf>>,
}

impl FunctionScopes {
    /// Switches the tracked directory to the one `node` runs in. Entering a
    /// function body starts from `call_cwd`, the directory of every call, or
    /// none when it is unknown, with an empty `pushd` stack. Leaving a body
    /// restores the directory and stack of the code around it.
    pub(super) fn enter(
        &mut self,
        node: Node<'_>,
        call_cwd: Option<&Path>,
        scan_cwd: &mut Option<PathBuf>,
        directory_stack: &mut Vec<Option<PathBuf>>,
    ) {
        let functions = enclosing(node);
        let kept = self
            .open
            .iter()
            .zip(&functions)
            .take_while(|(scope, function)| scope.function == **function)
            .count();
        while self.open.len() > kept {
            let Some(scope) = self.open.pop() else {
                break;
            };
            *scan_cwd = scope.outer_cwd;
            *directory_stack = scope.outer_stack;
        }
        for function in &functions[kept..] {
            self.open.push(Scope {
                function: *function,
                outer_cwd: std::mem::replace(scan_cwd, call_cwd.map(Path::to_owned)),
                outer_stack: std::mem::take(directory_stack),
            });
        }
    }
}

/// The function definitions whose body contains `node`, outermost first, as
/// node ids.
fn enclosing(node: Node<'_>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut child = node;
    while let Some(parent) = child.parent() {
        if parent.kind() == "function_definition"
            && parent.child_by_field_name("body") == Some(child)
        {
            out.push(parent.id());
        }
        child = parent;
    }
    out.reverse();
    out
}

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

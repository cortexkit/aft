use std::ops::RangeInclusive;

use tree_sitter::Node;

use super::LangId;

pub(super) fn applies(lang: LangId) -> bool {
    matches!(lang, LangId::C | LangId::Cpp | LangId::ObjC)
}

enum Boundary {
    Open,
    Close,
}

fn boundary(node: Node<'_>, source: &str) -> Option<Boundary> {
    if node.is_missing() {
        return None;
    }
    let directive = if node.kind() == "preproc_directive" {
        // Recovery can turn a conditional delimiter into a generic directive.
        source
            .get(node.byte_range())?
            .strip_prefix('#')?
            .trim_ascii_start()
    } else {
        node.kind().strip_prefix('#')?
    };
    match directive {
        "if" | "ifdef" | "ifndef" => Some(Boundary::Open),
        "endif" => Some(Boundary::Close),
        _ => None,
    }
}

fn error_site(node: Node<'_>, parent_is_error: bool) -> bool {
    let is_stray_token = |node: Node<'_>| !node.is_extra() && node.child_count() == 0;
    if node.is_error() {
        let mut cursor = node.walk();
        // Recovery can wrap complete declarations in a single ERROR. Judge
        // the stray tokens and nested errors, not the span of that wrapper.
        let has_error_site = node.children(&mut cursor).any(|child| {
            child.has_error() || child.is_error() || child.is_missing() || is_stray_token(child)
        });
        !has_error_site
    } else {
        node.is_missing() || (parent_is_error && is_stray_token(node))
    }
}

/// An error can be inconclusive only when it is local to a preprocessor
/// conditional. Pair the actual directive tokens, including those inside
/// recovery nodes, rather than trusting a recovered `preproc_if` node's span.
/// A paired region includes its `#elif` and `#else` branches; a comment or
/// string that just spells a directive cannot open a region.
pub(super) fn first_unconditional_error_line(root: Node<'_>, source: &str) -> Option<usize> {
    let mut opens = Vec::new();
    let mut regions: Vec<RangeInclusive<usize>> = Vec::new();
    let mut errors = Vec::new();
    let mut parents = Vec::new();
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        let start = node.start_position();
        match boundary(node, source) {
            Some(Boundary::Open) => opens.push((start.row, regions.len())),
            Some(Boundary::Close) => {
                if let Some((start_row, inner_regions)) = opens.pop() {
                    regions.truncate(inner_regions);
                    regions.push(start_row..=node.end_position().row);
                }
            }
            None => {}
        }
        if error_site(node, parents.last().copied().unwrap_or(false)) {
            let end = node.end_position();
            let last_row = end.row - usize::from(end.column == 0 && end.row > start.row);
            errors.push((start, last_row, node.is_missing()));
        }
        if cursor.goto_first_child() {
            parents.push(node.is_error());
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            parents.pop();
        }
    }
    errors.into_iter().find_map(|(start, last_row, missing)| {
        // A zero-width insertion at the start of the line after #endif can
        // belong to syntax that ended in the branch. Real tokens need to be
        // inside a branch; mere line adjacency is not sufficient.
        let index = regions.partition_point(|region| *region.end() < start.row);
        let inside = regions
            .get(index)
            .is_some_and(|region| region.contains(&start.row) && region.contains(&last_row));
        let after =
            missing && start.column == 0 && index > 0 && *regions[index - 1].end() + 1 == start.row;
        (!inside && !after).then_some(start.row + 1)
    })
}

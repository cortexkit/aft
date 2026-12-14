use std::collections::HashMap;

use tree_sitter::Node;

pub(super) type HeredocArgs<'tree> = HashMap<Node<'tree>, Vec<Node<'tree>>>;

pub(super) fn arguments(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children_by_field_name("argument", &mut cursor)
        .collect()
}

pub(super) fn after_opener(command: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    command
        .parent()
        .filter(|parent| parent.kind() == "redirected_statement")
        .and_then(|parent| parent.child_by_field_name("redirect"))
        .filter(|redirect| redirect.kind() == "heredoc_redirect")
        .into_iter()
        .flat_map(arguments)
}

pub(super) fn permission_commands(root: Node<'_>) -> Option<(Vec<Node<'_>>, HeredocArgs<'_>)> {
    let mut commands = Vec::new();
    let mut heredoc_args = HashMap::new();
    for node in super::heredoc::preorder(root) {
        match node.kind() {
            "command" => commands.push(node),
            "heredoc_redirect" => recover(node, &mut heredoc_args)?,
            _ => {}
        }
    }
    Some((commands, heredoc_args))
}

fn recover<'tree>(node: Node<'tree>, out: &mut HeredocArgs<'tree>) -> Option<()> {
    let mut cursor = node.walk();
    for redirect in node.children_by_field_name("redirect", &mut cursor) {
        // The grammar can put command arguments in the same file redirect
        // as its destination. Do not silently drop those words from argv.
        let mut cursor = redirect.walk();
        if redirect.kind() == "file_redirect"
            && redirect
                .children_by_field_name("destination", &mut cursor)
                .nth(1)
                .is_some()
        {
            return None;
        }
    }

    let tail = arguments(node);
    if tail.is_empty() {
        return Some(());
    }

    // The grammar stores words after a heredoc opener on the redirect, not
    // the command. Only reconstruct argv for a single simple command, when
    // no other redirects can obscure the word boundaries. A leading
    // assignment might change what runs without showing up in rebuilt argv.
    let statement = node
        .parent()
        .filter(|parent| parent.kind() == "redirected_statement")?;
    let owner = statement
        .child_by_field_name("body")
        .filter(|body| body.kind() == "command")?;
    let mut cursor = statement.walk();
    let mut owner_cursor = owner.walk();
    if statement
        .children_by_field_name("redirect", &mut cursor)
        .nth(1)
        .is_some()
        || owner.child_by_field_name("redirect").is_some()
        || owner
            .named_children(&mut owner_cursor)
            .any(|child| child.kind() == "variable_assignment")
        || statement
            .parent()
            .is_some_and(|parent| parent.kind() == "redirected_statement")
    {
        return None;
    }
    out.insert(owner, tail).is_none().then_some(())
}

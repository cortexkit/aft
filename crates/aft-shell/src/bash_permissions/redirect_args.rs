//! Command arguments that the grammar files under a file redirect.
//!
//! tree-sitter-bash makes every word after a file redirect's target another
//! `destination` of that redirect. `git > /dev/null push --force` parses as
//! the command `git` with one redirect whose destinations are `/dev/null`,
//! `push` and `--force`. Bash reads only the operator and one target word
//! (no word at all after a descriptor close such as `<&-`) and passes every
//! later word to the command as an argument, in the order written. So bash
//! runs `git push --force` there, with its output sent to /dev/null.
//!
//! Every reader of a command's argv must take its words from here. Otherwise
//! a redirect placed before the arguments hides them from argument-keyed
//! permission rules and from the wrapper models, and the hidden words are
//! mistaken for files the command writes.

use std::collections::HashSet;

use tree_sitter::Node;

/// Destination words after the target of a `file_redirect`, which bash
/// passes to the command as arguments. Word boundaries are not checked here:
/// permission decisions use [`arguments`], which refuses unclear boundaries.
pub(super) fn trailing(redirect: Node<'_>) -> Vec<Node<'_>> {
    if redirect.kind() != "file_redirect" {
        return Vec::new();
    }
    let mut cursor = redirect.walk();
    let closes = redirect
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), "<&-" | ">&-"));
    redirect
        .children_by_field_name("destination", &mut cursor)
        // A descriptor close has no target word; anything else has one.
        .skip(usize::from(!closes))
        .collect()
}

/// The redirects bash applies to `command`: its own, written before the
/// command name or as here-strings among its arguments, and those of the
/// statement that wraps it. A redirect after the last command of a list,
/// pipeline or `!` belongs to that command, and so do the words after its
/// target (see [`super::scan::redirect_wrapper`]).
pub(super) fn owned(command: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = command.walk();
    let mut redirects: Vec<_> = command
        .children_by_field_name("redirect", &mut cursor)
        .collect();
    if let Some((statement, _)) = super::scan::redirect_wrapper(command) {
        let mut cursor = statement.walk();
        redirects.extend(statement.children_by_field_name("redirect", &mut cursor));
    }
    redirects
}

/// The words bash passes to `command` after its name, in source order: its
/// `argument` nodes and every word after a file redirect's target. Words
/// after a heredoc opener are not included (see [`super::heredoc_args`]).
///
/// Returns `None` when the boundary between two of those words, or between
/// the target and the first of them, can't be proved from the source: no
/// space between them, a line continuation or an escaped blank, or a
/// redirect before the command name, where the extra words would be the
/// command name itself.
pub(super) fn arguments<'tree>(command: Node<'tree>, source: &str) -> Option<Vec<Node<'tree>>> {
    let head = command.child_by_field_name("name")?;
    let mut args = super::heredoc_args::arguments(command);
    for redirect in owned(command) {
        let words = trailing(redirect);
        if words.is_empty() {
            continue;
        }
        if redirect.start_byte() < head.start_byte() {
            return None;
        }
        for word in words {
            if super::scan_limit::expired() {
                return None;
            }
            let end = word.prev_sibling()?.end_byte();
            let gap = source.as_bytes().get(end..word.start_byte())?;
            if gap.is_empty()
                || !gap.iter().all(|byte| matches!(byte, b' ' | b'\t'))
                || source.as_bytes().get(end.checked_sub(1)?) == Some(&b'\\')
            {
                return None;
            }
            args.push(word);
        }
    }
    args.sort_unstable_by_key(Node::start_byte);
    Some(args)
}

/// Whether some file redirect has words after its target that no simple
/// command owns, as in `{ git; } > x push` or `(git) > x push`. Bash refuses
/// those lines, but the scanner can't tell which command would get the words.
pub(super) fn orphaned(root: Node<'_>) -> bool {
    let mut owned_redirects = HashSet::new();
    let mut with_words = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "command" => owned_redirects.extend(owned(node).iter().map(Node::id)),
            "file_redirect" if !trailing(node).is_empty() => with_words.push(node.id()),
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    with_words.iter().any(|id| !owned_redirects.contains(id))
}

/// Redirects on a compound command, such as `( echo a ) > ~/x`,
/// `{ …; } > f` or `while …; done < list`, and redirects with no command
/// at all (`true; > ~/x`, `cat f | > w`, `x=$(< f)`). No simple command owns them, so
/// [`owned`] never returns them, yet bash opens them before the compound
/// command runs, or, for a redirect with no command, where it stands in the
/// line. Returns each such statement with the node its redirects apply to
/// (the statement itself for a redirect with no command), in source order.
/// Bash opens the redirects just before that node runs, in the working
/// directory of that moment. Redirects that belong to a function definition
/// are left out: they open at each call (see [`function_redirects`]).
pub(super) fn compound_statements(root: Node<'_>) -> Vec<(Node<'_>, Node<'_>)> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "redirected_statement" && node.child_by_field_name("body").is_none() {
            out.push((node, node));
        } else if node.kind() == "redirected_statement" && owner(node).is_none() {
            if let Some(subject) = subject(node).filter(|subject| !is_function(*subject)) {
                out.push((node, subject));
            }
        } else if node.kind() == "file_redirect"
            && node.parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    "command_substitution" | "process_substitution"
                )
            })
        {
            // The grammar puts a substitution's lone redirect directly
            // under the substitution, without a redirected statement.
            out.push((node, node));
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    out.sort_by_key(|(statement, subject)| (subject.start_byte(), statement.start_byte()));
    out
}

/// The compound statements whose redirects bash opens just before `node`
/// runs: those [`compound_statements`] pairs with `node`.
#[cfg(unix)]
pub(super) fn compound_statements_of(node: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut child = node;
    while let Some(parent) = child.parent() {
        match parent.kind() {
            "redirected_statement" if parent.child_by_field_name("body") == Some(child) => {
                if owner(parent).is_none() && !is_function(node) {
                    out.push(parent);
                }
            }
            "list" | "pipeline" | "negated_command" if last_named_child(parent) == Some(child) => {}
            _ => break,
        }
        child = parent;
    }
    out
}

/// The redirects of compound commands that enclose `command`, innermost
/// first, including those of an enclosing function definition. They apply
/// to every command the compound command or function runs.
pub(super) fn compound_redirects(command: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut child = command;
    while let Some(parent) = child.parent() {
        if parent.kind() == "function_definition"
            && parent.child_by_field_name("body") == Some(child)
        {
            let mut cursor = parent.walk();
            out.extend(parent.children_by_field_name("redirect", &mut cursor));
        } else if parent.kind() == "redirected_statement"
            && parent.child_by_field_name("body") == Some(child)
            && owner(parent).is_none()
            && subject(parent).is_some_and(|subject| {
                subject.start_byte() <= command.start_byte()
                    && command.end_byte() <= subject.end_byte()
            })
        {
            let mut cursor = parent.walk();
            out.extend(parent.children_by_field_name("redirect", &mut cursor));
        }
        child = parent;
    }
    out
}

/// Redirects written after a function definition's body, as in
/// `f() { …; } > file`. Bash opens them each time the function is called,
/// in the working directory of that moment, not where it is defined.
///
/// With two or more such redirects, tree-sitter files only the first under
/// the `function_definition` and puts the rest on a `redirected_statement`
/// whose body is the definition. Bash reads them all as part of the
/// definition, so both kinds are returned.
pub(super) fn function_redirects(root: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let defines_function = match node.kind() {
            "function_definition" => true,
            "redirected_statement" => {
                owner(node).is_none() && subject(node).is_some_and(is_function)
            }
            _ => false,
        };
        if defines_function {
            let mut cursor = node.walk();
            out.extend(node.children_by_field_name("redirect", &mut cursor));
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    out.sort_by_key(Node::start_byte);
    out
}

fn is_function(node: Node<'_>) -> bool {
    node.kind() == "function_definition"
}

/// Whether a redirect's words hold a command: a command substitution
/// (`$( )` or backticks) or a process substitution (`<( )`, `>( )`) in its
/// target, here-string word or heredoc body. On a function definition those
/// commands run at every call, in the directory of the call.
pub(super) fn runs_commands(redirect: Node<'_>) -> bool {
    let mut stack = vec![redirect];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "command_substitution" | "process_substitution") {
            return true;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    false
}

/// The simple command that owns a statement's redirects: the statement's
/// body, or the last command of a list, pipeline or `!` that is its body.
fn owner(statement: Node<'_>) -> Option<Node<'_>> {
    let mut body = statement.child_by_field_name("body")?;
    while matches!(body.kind(), "list" | "pipeline" | "negated_command") {
        body = last_named_child(body)?;
    }
    (body.kind() == "command"
        && super::scan::redirect_wrapper(body).map(|(wrapper, _)| wrapper) == Some(statement))
    .then_some(body)
}

/// The node a compound statement's redirects apply to: the last part of a
/// list or pipeline that is its body, since bash binds a redirect to that part.
fn subject(statement: Node<'_>) -> Option<Node<'_>> {
    let mut body = statement.child_by_field_name("body")?;
    loop {
        body = match body.kind() {
            "list" | "pipeline" | "negated_command" => last_named_child(body)?,
            "redirected_statement" => body.child_by_field_name("body")?,
            _ => return Some(body),
        };
    }
}

fn last_named_child(node: Node<'_>) -> Option<Node<'_>> {
    node.named_child(node.named_child_count().checked_sub(1)? as u32)
}

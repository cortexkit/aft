//! Newlines that bash reads differently from the grammar's parse.
//!
//! Bash ends a simple command, a declaration, an `unset`, a redirect, a `[`
//! test and every other construct not listed in [`newline_allowed`] at an
//! unescaped newline. It reads a newline as a command separator, or skips it
//! as blank space, only inside command lists (the whole line, `{ }`,
//! `( )`, `$( )`, loop and `if` bodies, case items, function bodies), after
//! `|`, `|&`, `&&` and `||`, before a heredoc body, and inside arithmetic,
//! array and quoted text.
//!
//! tree-sitter-bash can still put a newline between two children of other
//! nodes. After a pipeline of three or more stages it reads
//! `a 2>&1 | b | unset⏎rm important⏎git push 2>&1` as one `unset` whose
//! operands are `rm important git push`, so no rule on `rm` or `git push`
//! would apply, though bash runs both. Rather than list the node kinds the
//! grammar can join lines into, a newline anywhere outside the places above
//! makes the line unreadable.

use tree_sitter::Node;

/// Where a node sits, which decides what bash does with a newline in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    /// Ordinary shell syntax.
    Shell,
    /// Inside `((…))`, `$((…))` or a C-style `for` header: bash treats a
    /// newline as blank space there.
    Arithmetic,
    /// Inside `[[ … ]]`: bash skips newlines only where a new term begins.
    Condition,
    /// On a heredoc opener's line, before its body. Bash starts the body
    /// right after the first unescaped newline, so a newline that the
    /// grammar reads anywhere else on that line (after a `|` or `&&` that
    /// follows the opener, say) would begin the body in bash instead.
    HeredocOpener,
}

/// Whether the tree places an unescaped newline where bash would not read
/// it the same way: as a separator between commands, or as blank space.
pub(super) fn joins_lines(root: Node<'_>, source: &str) -> bool {
    misread(root, source, Context::Shell)
}

fn misread(node: Node<'_>, source: &str, outer: Context) -> bool {
    let context = context(node, outer);
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    if children.is_empty() {
        // The parse reads a newline between two commands as `;` where the
        // grammar would join the lines (`super::super::heredoc::parse_checked`).
        if node.kind() == ";" && &source[node.byte_range()] == "\n" {
            return false;
        }
        return !LITERAL_LEAVES.contains(&node.kind())
            && unquoted_newline(&source[node.byte_range()]);
    }
    // A comment runs to the end of its line, so the newline after it means
    // what it would mean without the comment: pair the children around it.
    let comment_ends: Vec<usize> = children
        .iter()
        .filter(|child| child.kind() == "comment")
        .map(Node::end_byte)
        .collect();
    let mut prev = None;
    let mut from = node.start_byte();
    let words = children.iter().copied().filter(|c| c.kind() != "comment");
    for next in words.map(Some).chain([None]) {
        let to = next.map_or(node.end_byte(), |next| next.start_byte());
        let newlines = unescaped_newlines(source, from..to, &comment_ends);
        if newlines > 0 && !newline_allowed(node, context, prev, next) {
            return true;
        }
        if let Some(next) = next {
            prev = Some(next);
            from = next.end_byte();
        }
    }
    children.into_iter().any(|child| {
        let inner = if context == Context::HeredocOpener
            && node.kind() == "heredoc_redirect"
            && matches!(child.kind(), "heredoc_body" | "heredoc_end")
        {
            // The body is literal text; its expansions are ordinary shell.
            Context::Shell
        } else {
            context
        };
        misread(child, source, inner)
    })
}

/// Leaf tokens whose newlines are part of quoted or heredoc text.
const LITERAL_LEAVES: &[&str] = &[
    "string_content",
    "raw_string",
    "ansi_c_string",
    "heredoc_content",
    "heredoc_body",
    "comment",
];

/// Node kinds that keep an arithmetic or `[[ ]]` context for their children.
const EXPRESSIONS: &[&str] = &[
    "binary_expression",
    "unary_expression",
    "ternary_expression",
    "postfix_expression",
    "parenthesized_expression",
    "test_operator",
];

fn context(node: Node<'_>, outer: Context) -> Context {
    let first = node.child(0).map(|child| child.kind());
    match node.kind() {
        "heredoc_redirect" => Context::HeredocOpener,
        _ if outer == Context::HeredocOpener => Context::HeredocOpener,
        "arithmetic_expansion" | "c_style_for_statement" => Context::Arithmetic,
        "compound_statement" if first == Some("((") => Context::Arithmetic,
        "test_command" if first == Some("[[") => Context::Condition,
        kind if EXPRESSIONS.contains(&kind) && outer != Context::Shell => outer,
        _ => Context::Shell,
    }
}

/// Whether bash reads a newline between `prev` and `next`, children of
/// `node` (`None` at either end of the node), as the grammar does.
fn newline_allowed(
    node: Node<'_>,
    context: Context,
    prev: Option<Node<'_>>,
    next: Option<Node<'_>>,
) -> bool {
    let kind = |node: Option<Node<'_>>| node.map_or("", |node| node.kind());
    // Quoted text and heredoc bodies keep their newlines as text.
    if matches!(
        node.kind(),
        "string" | "translated_string" | "heredoc_body" | "raw_string"
    ) {
        return true;
    }
    // A heredoc body begins after the first unescaped newline. The grammar
    // starts the body node after any blank lines that open it, so the gap
    // can hold more than one newline; it holds only blanks.
    if kind(next) == "heredoc_body" {
        return true;
    }
    match context {
        Context::HeredocOpener => return false,
        Context::Arithmetic => return true,
        Context::Condition => return matches!(kind(prev), "[[" | "&&" | "||" | "!" | "("),
        Context::Shell => {}
    }
    let body = node.child_by_field_name("body");
    match node.kind() {
        // Command lists: a newline separates two commands.
        "program"
        | "compound_statement"
        | "subshell"
        | "do_group"
        | "command_substitution"
        | "process_substitution"
        | "if_statement"
        | "elif_clause"
        | "else_clause"
        | "while_statement" => true,
        // Bash skips newlines between the elements of `a=( … )`.
        "array" => true,
        "list" => matches!(kind(prev), "&&" | "||"),
        "pipeline" => matches!(kind(prev), "|" | "|&"),
        // `case WORD ⏎ in ⏎ item … ⏎ esac`, never between `case` and WORD.
        "case_statement" => kind(prev) != "case",
        // Inside an item, only after the pattern's `)`.
        "case_item" => {
            let paren = (0..node.child_count())
                .filter_map(|index| node.child(index as u32))
                .find(|child| child.kind() == ")");
            paren.is_some_and(|paren| prev.is_some_and(|prev| paren.end_byte() <= prev.end_byte()))
        }
        // `for x in a b ⏎ do …` and `for x ⏎ in …`, never between the words.
        "for_statement" => next.is_some() && next == body || kind(next) == "in",
        // `f() ⏎ { …; }`, never before its redirects.
        "function_definition" => next.is_some() && next == body,
        _ => false,
    }
}

/// The newlines in `range` that end a line: not escaped by an odd run of
/// backslashes. A backslash that ends a comment is part of the comment.
fn unescaped_newlines(
    source: &str,
    range: std::ops::Range<usize>,
    comment_ends: &[usize],
) -> usize {
    let bytes = source.as_bytes();
    (range.start..range.end.min(bytes.len()))
        .filter(|&at| bytes[at] == b'\n')
        .filter(|&at| {
            if comment_ends.binary_search(&at).is_ok() {
                return true;
            }
            let run = bytes[..at]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count();
            run % 2 == 0
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::unescaped_newlines;

    #[test]
    fn backslash_runs_decide_whether_a_newline_is_escaped() {
        for (source, expected) in [
            ("c \\\nd", 0),
            // An escaped backslash, then a real newline.
            ("c \\\\\nd", 1),
            ("c \\\\\\\nd", 0),
            ("c\n\nd", 2),
        ] {
            assert_eq!(
                unescaped_newlines(source, 0..source.len(), &[]),
                expected,
                "{source:?}"
            );
        }
        // A comment's last backslash does not escape the newline after it.
        let source = "a # c \\\nb";
        assert_eq!(unescaped_newlines(source, 0..source.len(), &[7]), 1);
    }
}

/// Whether a token's text holds a newline outside quotes that no backslash
/// escapes.
fn unquoted_newline(text: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for ch in text.chars() {
        match (quote, ch) {
            (_, _) if escaped => escaped = false,
            (None | Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(ch),
            (Some(open), close) if open == close => quote = None,
            (None, '\n') => return true,
            _ => {}
        }
    }
    false
}

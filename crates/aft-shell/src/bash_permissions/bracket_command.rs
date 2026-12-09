//! Bash treats `[` as an ordinary command name, not a conditional opener.
//! The grammar instead parses its arguments as a conditional, so it can
//! mistake a real redirect for a comparison, or reject a quoted operator.
//!
//! Parse with `_` in place of each standalone `[` that can be proved to be
//! an entire simple command name. This changes neither word boundaries nor
//! byte offsets: `[` on its own has no closing bracket and is not a glob.
//! Read all node text from the original source, including the head and the
//! `]` argument, which the grammar no longer treats as special.

use tree_sitter::{Node, Tree};

use super::{comparison_word, heredoc};

pub(super) fn parse_checked(source: &str) -> Option<Tree> {
    repair(source).or_else(|| parse_words(source))
}

fn parse_words(source: &str) -> Option<Tree> {
    comparison_word::repair(source).or_else(|| heredoc::parse_checked(source))
}

fn repair(source: &str) -> Option<Tree> {
    let bytes = source.as_bytes();
    let mut candidates: Vec<_> = source
        .match_indices('[')
        .map(|(at, _)| at)
        .filter(|&at| isolated(bytes, at))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let mut copy = bytes.to_vec();
    for &at in &candidates {
        copy[at] = b'_';
    }
    // The first parse only selects candidates, so its recovery nodes never
    // influence permission checks. Put back brackets in quotes, comments,
    // heredoc text, arguments, or any location other than an exact head.
    let scout = heredoc::parse(std::str::from_utf8(&copy).ok()?)?;
    candidates.retain(|&at| {
        let head = is_plain_head(&scout, at);
        if !head {
            copy[at] = b'[';
        }
        head
    });
    if candidates.is_empty() {
        return None;
    }

    // Restoring other brackets can change the parse. Require a fully checked
    // tree from the final copy and prove every remaining replacement again.
    let tree = parse_words(std::str::from_utf8(&copy).ok()?)?;
    candidates
        .into_iter()
        .all(|at| is_plain_head(&tree, at))
        .then_some(tree)
}

fn isolated(bytes: &[u8], at: usize) -> bool {
    let separator = |byte: u8| {
        matches!(
            byte,
            b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')'
        )
    };
    let left = at == 0 || (separator(bytes[at - 1]) && (at < 2 || bytes[at - 2] != b'\\'));
    let right = match bytes.get(at + 1) {
        None => true,
        // A process substitution glued to a word is part of that word.
        Some(b'<' | b'>') => bytes.get(at + 2) != Some(&b'('),
        Some(&byte) => separator(byte),
    };
    left && right
}

fn is_plain_head(tree: &Tree, at: usize) -> bool {
    let range = at..at + 1;
    let Some(word) = tree.root_node().descendant_for_byte_range(at, at + 1) else {
        return false;
    };
    word.kind() == "word"
        && word.byte_range() == range
        && word.parent().is_some_and(|name| {
            name.kind() == "command_name"
                && name.byte_range() == range
                && name.parent().is_some_and(|command| {
                    command.kind() == "command" && command.child_by_field_name("name") == Some(name)
                })
        })
}

/// The grammar puts words after a file redirect's target in its `destination`
/// field, not on the command. Bash consumes one word for the redirect and
/// passes the rest as arguments. Refuse ambiguous boundaries instead of
/// dropping words that could be test operators, such as `-v`.
pub(super) fn arguments<'tree>(command: Node<'tree>, source: &str) -> Option<Vec<Node<'tree>>> {
    let head = command.child_by_field_name("name")?;
    let mut args = super::heredoc_args::arguments(command);
    let mut cursor = command.walk();
    let inline = command.children_by_field_name("redirect", &mut cursor);
    let wrapped = super::scan::redirect_wrapper(command, true);
    let trailing = wrapped.into_iter().flat_map(|(wrapper, _)| {
        let mut cursor = wrapper.walk();
        wrapper
            .children_by_field_name("redirect", &mut cursor)
            .collect::<Vec<_>>()
    });
    for redirect in inline
        .chain(trailing)
        .filter(|node| node.kind() == "file_redirect")
    {
        let mut cursor = redirect.walk();
        let mut words = redirect.children_by_field_name("destination", &mut cursor);
        let Some(first) = words.next() else {
            continue;
        };
        let mut end = first.end_byte();
        for arg in words {
            let gap = source.as_bytes().get(end..arg.start_byte())?;
            if redirect.start_byte() < head.start_byte()
                || gap.is_empty()
                || !gap.iter().all(|byte| matches!(byte, b' ' | b'\t'))
                || source.as_bytes().get(end - 1) == Some(&b'\\')
            {
                return None;
            }
            args.push(arg);
            end = arg.end_byte();
        }
    }
    args.sort_unstable_by_key(Node::start_byte);
    Some(args)
}

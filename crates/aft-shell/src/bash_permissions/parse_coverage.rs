//! Source text the bash grammar drops without reporting an error.
//!
//! tree-sitter-bash 0.25 can leave a source byte outside every token with no
//! `ERROR` node. Three cases are known: a lone `-` before an assignment word
//! (`- x=1; ls` parses as the assignment `x=1` and `ls`), a lone `-` before
//! a redirect (`python3 - <<'PY'` parses as `python3` and the heredoc), and
//! a backslash that escapes a leading space (`\ ls` parses as `ls`). The
//! shell reads each as part of a word, so it runs a program, `-` or ` ls`,
//! or passes an argument that no node of the tree names. A parse is
//! therefore usable only when every byte outside its leaf tokens is a space,
//! a tab, a newline, or a backslash-newline line continuation that sits
//! beside a blank (see [`blank`]). Comments are leaf tokens of their own, and
//! the literal text of a heredoc body counts as part of the body.
//!
//! `python3 - <<'PY'` is the common way to run an inline script, so a lone
//! `-` before a redirect is repaired instead of refused: see
//! [`dashes_before_redirects`].

use std::ops::Range;

use tree_sitter::Tree;

/// Whether every byte of `source` that the shell reads as part of a command
/// lies inside a leaf token of `tree`. The tree may come from a same-length
/// copy of `source`, because only byte ranges are compared.
pub(super) fn every_byte_parsed(source: &str, tree: &Tree) -> bool {
    dropped_gaps(source, tree).is_empty()
}

/// The offsets of `-` words the grammar dropped, when those are the only
/// bytes it dropped and each one is set off by a space or tab on both sides
/// and directly followed by a redirect. Parsing a same-length copy with `_`
/// at these offsets makes each one an ordinary word node, which the scanner
/// then reads from the original source as `-`. `None` when the tree dropped
/// anything else, such as the `-` of `- x=1` or a `-` that starts the line.
pub(super) fn dashes_before_redirects(source: &str, tree: &Tree) -> Option<Vec<usize>> {
    let gaps = dropped_gaps(source, tree);
    if gaps.is_empty() {
        return None;
    }
    let redirects: Vec<usize> = super::heredoc::preorder(tree.root_node())
        .into_iter()
        .filter(|node| {
            matches!(
                node.kind(),
                "file_redirect" | "heredoc_redirect" | "herestring_redirect"
            )
        })
        .map(|node| node.start_byte())
        .collect();
    let bytes = source.as_bytes();
    let spaced = |at: usize| matches!(bytes.get(at), Some(b' ' | b'\t'));
    gaps.into_iter()
        .map(|gap| {
            let mut words = gap.clone().filter(|&at| !matches!(bytes[at], b' ' | b'\t'));
            let dash = words.next().filter(|&at| bytes[at] == b'-')?;
            (words.next().is_none()
                && dash > 0
                && spaced(dash - 1)
                && spaced(dash + 1)
                && redirects.contains(&gap.end))
            .then_some(dash)
        })
        .collect()
}

/// Ranges of `source` outside every token of `tree` that hold more than
/// blanks and line continuations.
fn dropped_gaps(source: &str, tree: &Tree) -> Vec<Range<usize>> {
    let mut tokens = Vec::new();
    for node in super::heredoc::preorder(tree.root_node()) {
        if node.child_count() == 0 {
            tokens.push((node.start_byte(), node.end_byte()));
        } else if node.kind() == "heredoc_body" {
            // The grammar gives a heredoc body's expansions and its end
            // marker their own nodes but leaves the literal text between
            // them to the body itself. That text is data, not shell words,
            // and `parse_checked` has already matched the body's extent to
            // the shell's. Text inside its expansions is still checked.
            let mut at = node.start_byte();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                tokens.push((at, child.start_byte()));
                at = child.end_byte();
            }
            tokens.push((at, node.end_byte()));
        }
    }
    // A heredoc body follows the rest of its command line in the source, so
    // preorder is not source order.
    tokens.sort_unstable();
    let bytes = source.as_bytes();
    let mut gaps = Vec::new();
    let mut at = 0;
    for (start, end) in tokens.into_iter().chain([(bytes.len(), bytes.len())]) {
        let start = start.min(bytes.len());
        if start > at && !blank(bytes, at..start) {
            gaps.push(at..start);
        }
        at = at.max(end);
    }
    gaps
}

/// Whether `gap` of `source` holds only spaces, tabs, newlines and
/// backslash-newline line continuations, which separate words without being
/// part of one.
///
/// The shell deletes a backslash-newline before it splits the line into
/// words, so the bytes on either side join: `gi\<newline>t` is the word
/// `git`, and `a\<newline>#` is the word `a#`, not a comment. The grammar
/// ends a word at the backslash instead. A continuation is therefore a word
/// break only when a blank in the gap (or the start or end of the source)
/// already sits beside it. Whitespace inside a token may be quoted or
/// escaped; it does not separate words. Consecutive continuations disappear
/// together, so their newlines are not separators either.
fn blank(source: &[u8], gap: Range<usize>) -> bool {
    let mut at = gap.start;
    while at < gap.end {
        at += match source[at] {
            b' ' | b'\t' | b'\n' => 1,
            b'\\' if at + 1 < gap.end && source[at + 1] == b'\n' => {
                let mut end = at + 2;
                while source[end..gap.end].starts_with(b"\\\n") {
                    end += 2;
                }
                let before =
                    at == 0 || (at > gap.start && matches!(source[at - 1], b' ' | b'\t' | b'\n'));
                let after = end == source.len()
                    || (end < gap.end && matches!(source[end], b' ' | b'\t' | b'\n'));
                if !before && !after {
                    return false;
                }
                end - at
            }
            _ => return false,
        };
    }
    true
}

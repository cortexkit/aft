//! Bare `==` and `=~` words at the end of a simple command.
//!
//! tree-sitter-bash 0.25 reads `==` and `=~` among a simple command's
//! arguments as a comparison operator that must be followed by an operand.
//! When nothing follows on the line, `echo ==`, `echo == | cat` and
//! `printf '%s\n' ==` fail to parse, and `echo ==` followed by a newline and
//! another command parses as one command whose operand is that command's
//! first word. Bash reads both spellings in that position as plain literal
//! words: they hold no quote, expansion or glob character, and a word that
//! starts with `=` is never an assignment, so the `~` in `=~` is not a tilde
//! prefix. (An operator with an operand on the same line parses as bash runs
//! it; `super::readability` reads that form.)
//!
//! [`repair`] writes `__`, a plain word of the same length, over every such
//! word that ends its command on its line, and parses that copy with
//! [`parse_checked`]. A word qualifies when it is exactly `==` or `=~`, follows
//! a space or tab, and is followed, after optional blanks, by the end of the
//! line or input, `;`, `&`, `|`, `)`, `<`, `>` or a comment. The copy is used
//! only when every rewritten word is a whole `word` argument of a simple
//! command in the copy's tree. A rewrite inside quotes, a comment, a heredoc
//! body, a redirect target, an assignment, a `[[ ]]` or `[ ]` condition,
//! `(( ))`, or a `case` or `for` word therefore refuses the copy, and the
//! caller parses the original line as usual. Bash reads `==`, `=~` and `__`
//! in those argument positions as single literal words with the same
//! boundaries, so a copy that passes the checks splits the line as bash does.
//!
//! Every byte outside the rewritten words is the same in both strings, and
//! node ranges are the same, so callers read node text from the original
//! command and see `==` or `=~`, as bash passes it.

use std::ops::Range;

use tree_sitter::Tree;

use super::heredoc::parse_checked;

/// A checked tree for `command`, parsed from a same-length copy, when
/// `command` has a bare `==` or `=~` word ending a simple command. See the
/// module documentation.
pub(super) fn repair(command: &str) -> Option<Tree> {
    let words = trailing_words(command.as_bytes());
    if words.is_empty() {
        return None;
    }
    let mut copy = command.as_bytes().to_vec();
    for word in &words {
        copy[word.clone()].fill(b'_');
    }
    let copy = String::from_utf8(copy).ok()?;
    let tree = parse_checked(&copy)?;
    words
        .iter()
        .all(|word| is_command_argument(&tree, word))
        .then_some(tree)
}

/// The byte ranges of every `==` or `=~` that bash would read as a whole word
/// ending its command on its line. Quoting is not tracked here: a range inside
/// a quoted string or other construct fails the tree check in [`repair`].
fn trailing_words(bytes: &[u8]) -> Vec<Range<usize>> {
    (1..bytes.len().saturating_sub(1))
        .filter(|&at| {
            matches!(&bytes[at..at + 2], b"==" | b"=~")
                && matches!(bytes[at - 1], b' ' | b'\t')
                && ends_command(&bytes[at + 2..])
        })
        .map(|at| at..at + 2)
        .collect()
}

/// Whether `rest`, the text right after a word, ends that word and its
/// command on the same line. A `#` starts a comment only after a blank;
/// glued to the word it would be part of it.
fn ends_command(rest: &[u8]) -> bool {
    let blanks = rest
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(rest.len());
    match rest.get(blanks) {
        None => true,
        Some(b'\n' | b';' | b'&' | b'|' | b')') => true,
        Some(b'#') => blanks > 0,
        // Bash joins a process substitution glued to a word into that word.
        Some(b'<' | b'>') => blanks > 0 || rest.get(1) != Some(&b'('),
        Some(_) => false,
    }
}

/// Whether `range` is exactly a plain `word` passed as an argument of a simple
/// command, not its name, a redirect target or part of a larger word.
fn is_command_argument(tree: &Tree, range: &Range<usize>) -> bool {
    let Some(node) = tree
        .root_node()
        .descendant_for_byte_range(range.start, range.end)
    else {
        return false;
    };
    node.kind() == "word"
        && node.byte_range() == *range
        && node.parent().is_some_and(|command| {
            command.kind() == "command"
                && command
                    .children_by_field_name("argument", &mut command.walk())
                    .any(|argument| argument == node)
        })
}

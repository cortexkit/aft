//! `!` in front of a loop or a branch.
//!
//! The grammar allows only simple commands behind `!`. It reads
//! `! for i in a; do git stash; done` as the three commands `for i in a`,
//! `do git stash` and `done`, without an error, so no rule for `git stash`
//! finds the command that Bash runs.
//!
//! [`repair`] writes a space over each such `!` and parses that copy. The `!`
//! only turns the exit status around, so the copy runs the same commands. A
//! `!` qualifies when it stands alone, only spaces, tabs or other such `!`
//! separate it from the shell word, and the copy's tree has the compound
//! statement start at that word. In quotes, a comment, a heredoc body or the
//! arguments of a command, the tree has no such statement there, and the `!`
//! is put back.
//!
//! Every other byte is the same in both strings, so callers read node text
//! from the original command.
//!
//! The scan follows the exit status of a `{ …; }` group to know the folder
//! of the commands behind `&&` and `||`. Without its `!`, such a group would
//! have the opposite status, so a negated group stays unreadable. The scan
//! takes the status of the statements above as unknown.

use std::collections::HashSet;

use tree_sitter::Tree;

use super::heredoc;

const OPENERS: [&str; 6] = ["for", "while", "until", "if", "case", "select"];

/// The tree that `parse` gives for a copy of `source` without the `!` in front
/// of its compound statements. `None` when there is no such `!`, or when the
/// copy can't be read.
pub(super) fn repair(source: &str, parse: fn(&str) -> Option<Tree>) -> Option<Tree> {
    let bytes = source.as_bytes();
    let mut found = negations(bytes);
    if found.is_empty() {
        return None;
    }
    let mut copy = bytes.to_vec();
    for &(at, _) in &found {
        copy[at] = b' ';
    }
    // The first parse only selects, as in `super::bracket_command`.
    let scout = heredoc::parse(std::str::from_utf8(&copy).ok()?)?;
    let starts = compound_starts(&scout);
    found.retain(|&(at, statement)| {
        let compound = starts.contains(&statement);
        if !compound {
            copy[at] = b'!';
        }
        compound
    });
    if found.is_empty() {
        return None;
    }
    let tree = parse(std::str::from_utf8(&copy).ok()?)?;
    let starts = compound_starts(&tree);
    found
        .into_iter()
        .all(|(_, statement)| starts.contains(&statement))
        .then_some(tree)
}

/// Each lone `!` in front of a statement, with the offset where that
/// statement starts. It goes from the end to the start, so each `!` of
/// `! ! for` takes the answer of the next one.
fn negations(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    for at in (0..bytes.len()).rev().filter(|&at| bytes[at] == b'!') {
        let starts_word = at == 0
            || matches!(
                bytes[at - 1],
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'`'
            );
        let blanks = bytes[at + 1..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        if !starts_word || blanks == 0 {
            continue;
        }
        let next = at + 1 + blanks;
        let statement = match found.last() {
            Some(&(later, statement)) if later == next => Some(statement),
            _ => opens_statement(&bytes[next..]).then_some(next),
        };
        found.extend(statement.map(|statement| (at, statement)));
    }
    found
}

fn opens_statement(word: &[u8]) -> bool {
    OPENERS.iter().any(|opener| {
        word.strip_prefix(opener.as_bytes()).is_some_and(|after| {
            after
                .first()
                .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'(' | b'!'))
        })
    })
}

fn compound_starts(tree: &Tree) -> HashSet<usize> {
    heredoc::preorder(tree.root_node())
        .into_iter()
        .filter(|node| {
            matches!(
                node.kind(),
                "for_statement"
                    | "c_style_for_statement"
                    | "while_statement"
                    | "if_statement"
                    | "case_statement"
            )
        })
        .map(|node| node.start_byte())
        .collect()
}

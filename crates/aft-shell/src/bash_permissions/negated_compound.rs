//! `!` in front of a loop, a branch or a group.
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
//! statement start at that word. In quotes, a comment, a heredoc body or the arguments of a
//! command, the tree has no such statement there, and the `!` is put back.
//!
//! Every other byte is the same in both strings, so callers read node text
//! from the original command.

use tree_sitter::Tree;

use super::heredoc;

const OPENERS: [&str; 7] = ["for", "while", "until", "if", "case", "select", "{"];

/// The tree that `parse` gives for a copy of `source` without the `!` in front
/// of its compound statements. `None` when there is no such `!`, or when the
/// copy can't be read.
pub(super) fn repair(source: &str, parse: fn(&str) -> Option<Tree>) -> Option<Tree> {
    let bytes = source.as_bytes();
    let mut found: Vec<(usize, usize)> = source
        .match_indices('!')
        .filter_map(|(at, _)| Some((at, statement_after(bytes, at)?)))
        .collect();
    if found.is_empty() {
        return None;
    }
    let mut copy = bytes.to_vec();
    for &(at, _) in &found {
        copy[at] = b' ';
    }
    // The first parse only selects, as in `super::bracket_command`.
    let scout = heredoc::parse(std::str::from_utf8(&copy).ok()?)?;
    found.retain(|&(at, statement)| {
        let compound = starts_compound(&scout, statement);
        if !compound {
            copy[at] = b'!';
        }
        compound
    });
    if found.is_empty() {
        return None;
    }
    let tree = parse(std::str::from_utf8(&copy).ok()?)?;
    found
        .into_iter()
        .all(|(_, statement)| starts_compound(&tree, statement))
        .then_some(tree)
}

/// Where the shell word behind a lone `!` at `at` starts.
fn statement_after(bytes: &[u8], at: usize) -> Option<usize> {
    let starts_word = at == 0
        || matches!(
            bytes[at - 1],
            b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'`'
        );
    let rest = &bytes[at + 1..];
    // Each `!` of `! ! for` is found by itself, so this skips the later ones.
    let mut skipped = 0;
    let mut after_blank = false;
    while let Some(&byte) = rest.get(skipped) {
        match byte {
            b' ' | b'\t' => after_blank = true,
            b'!' if after_blank => after_blank = false,
            _ => break,
        }
        skipped += 1;
    }
    let word = &rest[skipped..];
    let opens = OPENERS.iter().any(|opener| {
        word.strip_prefix(opener.as_bytes()).is_some_and(|after| {
            after
                .first()
                .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'(' | b'!'))
        })
    });
    (starts_word && after_blank && opens).then_some(at + 1 + skipped)
}

fn starts_compound(tree: &Tree, at: usize) -> bool {
    tree.root_node()
        .descendant_for_byte_range(at, at + 1)
        .and_then(|word| word.parent())
        .is_some_and(|statement| {
            statement.start_byte() == at
                && matches!(
                    statement.kind(),
                    "for_statement"
                        | "c_style_for_statement"
                        | "while_statement"
                        | "if_statement"
                        | "case_statement"
                        | "compound_statement"
                )
        })
}

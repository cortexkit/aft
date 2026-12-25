//! The words that a command of the line gets, for the report.
//!
//! The words come from the readers that the scan judges the command with
//! ([`redirect_args::arguments`] and [`Word`]), so the report can't show
//! another command than the one AFT asks about. A word that those readers
//! can't decode, or whose end the shell can see somewhere else than the
//! grammar, is unknown.

use tree_sitter::Node;

use super::super::{heredoc_args, indirect_word::Word, redirect_args};

/// The words of `node`, a part of a line, with `None` for each word that is
/// known only when the line runs. `None` for the whole when the part can't be
/// split into words. A part that starts no command, such as `A=1`, has none.
pub(super) fn of(node: Node<'_>, source: &str) -> Option<Vec<Option<String>>> {
    let words = match node.kind() {
        "command" => command_words(node, source)?,
        "declaration_command" | "unset_command" => {
            let mut cursor = node.walk();
            node.children(&mut cursor).collect()
        }
        "variable_assignment"
        | "variable_assignments"
        | "redirected_statement"
        | "file_redirect" => Vec::new(),
        "test_command" if node.child(0)?.kind() == "[[" => Vec::new(),
        _ => return None,
    };
    let mut argv: Vec<Option<String>> = Vec::with_capacity(words.len());
    for word in words {
        let raw = source[word.byte_range()].trim_start_matches([' ', '\t']);
        let start = word.end_byte() - raw.len();
        let starts = starts_word(source, start);
        if !starts && argv.last().is_some_and(Option::is_none) {
            // One word to the shell, in two pieces of the tree.
            continue;
        }
        let known = starts && ends_word(raw, &source[word.end_byte()..]);
        argv.push(known.then(|| decoded(word, raw)).flatten());
    }
    Some(argv)
}

fn command_words<'tree>(command: Node<'tree>, source: &str) -> Option<Vec<Node<'tree>>> {
    let mut cursor = command.walk();
    let mut more = cursor.goto_first_child();
    while more {
        let known = matches!(cursor.field_name(), Some("name" | "argument" | "redirect"))
            || matches!(
                cursor.node().kind(),
                "variable_assignment"
                    | "file_redirect"
                    | "heredoc_redirect"
                    | "herestring_redirect"
            );
        if !known {
            return None;
        }
        more = cursor.goto_next_sibling();
    }
    let mut words = vec![command.child_by_field_name("name")?];
    words.extend(redirect_args::arguments(command, source)?);
    words.extend(heredoc_args::after_opener(command));
    Some(words)
}

fn decoded(word: Node<'_>, raw: &str) -> Option<String> {
    // A whole `[` names a command; elsewhere it can start a pattern.
    if raw == "[" && word.kind() == "command_name" {
        return Some(raw.to_owned());
    }
    Word::from_raw(raw, false).as_deref().map(str::to_owned)
}

/// Whether the shell starts a new word at `start`. The grammar can split one
/// word where a line goes on after a backslash.
fn starts_word(source: &str, start: usize) -> bool {
    let mut before = &source[..start];
    while let Some(rest) = before.strip_suffix("\\\n") {
        before = rest;
    }
    let Some(last) = before.chars().next_back() else {
        return true;
    };
    match last {
        ' ' | '\t' => {
            let blank = before.trim_end_matches([' ', '\t']);
            // The first blank belongs to the word before it when a backslash
            // stands in front.
            before.len() - blank.len() > 1 || !blank.ends_with('\\')
        }
        '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' | '`' => true,
        _ => false,
    }
}

/// Whether the shell ends the word `raw` before `after`.
fn ends_word(raw: &str, mut after: &str) -> bool {
    while let Some(rest) = after.strip_prefix("\\\n") {
        after = rest;
    }
    match after.chars().next() {
        None | Some(' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '`') => true,
        // `2>file` and `{name}>file` name the descriptor of the redirect.
        Some('<' | '>') => !raw.bytes().all(|b| b.is_ascii_digit()) && !raw.ends_with('}'),
        _ => false,
    }
}

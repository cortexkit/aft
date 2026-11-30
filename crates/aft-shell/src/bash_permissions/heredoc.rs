//! Heredoc boundaries for the shared bash parse.
//!
//! tree-sitter-bash 0.25 decides where a heredoc body ends differently from
//! the shell:
//! - it ends the body at the first line that merely starts with the delimiter,
//!   so a body line `ENDING` ends `<<END`;
//! - it ignores leading whitespace before the delimiter, even for plain `<<`,
//!   and strips spaces as well as tabs for `<<-`;
//! - it does not join a backslash-newline in an unquoted body to the next line.
//!
//! The shell ends a body only at a line exactly equal to the delimiter, after
//! removing leading tabs for `<<-`. When the two disagree, commands the shell
//! runs can land inside what the grammar calls a heredoc body, or the parse
//! fails. Either way the permission rules for those commands never see them.
//!
//! [`parse_checked`] therefore checks every heredoc in the tree against the
//! shell's rule. On a mismatch it makes a same-length copy of the command in
//! which each body line the grammar would wrongly take as the end has its
//! first delimiter byte replaced by a different letter, and parses that copy
//! once. Node byte ranges are identical in both strings, so callers keep
//! reading text from the original command. If the second tree still disagrees,
//! or a heredoc's end cannot be settled at all (no terminator line, a
//! delimiter the grammar reads differently, a body whose first delimiter byte
//! cannot be replaced safely), parsing reports failure and callers fail closed.

use tree_sitter::{Node, Parser, Tree};

/// Parse `command` with tree-sitter-bash and return the tree only when it has
/// no syntax errors and every heredoc ends where the shell ends it.
pub(super) fn parse_checked(command: &str) -> Option<Tree> {
    let tree = parse(command)?;
    if !command.contains("<<") {
        return (!tree.root_node().has_error()).then_some(tree);
    }
    if !tree.root_node().has_error() && heredocs_match_shell(command, &tree) {
        return Some(tree);
    }
    // The grammar's mistakes can also break the parse (a false end leaves the
    // rest of the body as shell syntax), so repair from the first tree even
    // when it has errors. One repaired parse only; anything still wrong fails.
    let masked = masked_source(command, &tree)?;
    let tree = parse(&masked)?;
    (!tree.root_node().has_error() && heredocs_match_shell(command, &tree)).then_some(tree)
}

fn parse(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    parser.parse(source, None)
}

/// One `heredoc_start` node as the grammar placed it.
struct TreeHeredoc {
    /// Byte range of the delimiter word.
    word: (usize, usize),
    /// Where the grammar's body (or, for an empty body, its end) begins.
    body_hint: Option<usize>,
    /// Byte range of the grammar's `heredoc_end` node.
    end: Option<(usize, usize)>,
}

/// Where the shell finds one heredoc's body and terminator.
struct ShellHeredoc {
    /// Delimiter after quote removal.
    delimiter: String,
    /// Start of the first line that can belong to the body.
    body_start: usize,
    /// Start of the terminator line.
    end_line_start: usize,
    /// Start of the delimiter on the terminator line (after `<<-` tabs).
    end_word_start: usize,
    /// End of the terminator line, before its newline.
    end_line_end: usize,
}

impl ShellHeredoc {
    /// First byte after the terminator line and its newline.
    fn after(&self, source: &str) -> usize {
        (self.end_line_end + 1).min(source.len())
    }
}

fn collect(node: Node<'_>, out: &mut Vec<TreeHeredoc>) {
    if node.kind() == "heredoc_start" {
        let mut heredoc = TreeHeredoc {
            word: (node.start_byte(), node.end_byte()),
            body_hint: None,
            end: None,
        };
        if let Some(parent) = node.parent().filter(|p| p.kind() == "heredoc_redirect") {
            let mut cursor = parent.walk();
            for sibling in parent.children(&mut cursor) {
                match sibling.kind() {
                    "heredoc_body" if heredoc.body_hint.is_none() => {
                        heredoc.body_hint = Some(sibling.start_byte());
                    }
                    "heredoc_end" => {
                        heredoc.end = Some((sibling.start_byte(), sibling.end_byte()));
                        heredoc.body_hint.get_or_insert(sibling.start_byte());
                    }
                    _ => {}
                }
            }
        }
        out.push(heredoc);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect(child, out);
    }
}

fn tree_heredocs(tree: &Tree) -> Vec<TreeHeredoc> {
    let mut heredocs = Vec::new();
    collect(tree.root_node(), &mut heredocs);
    heredocs.sort_by_key(|heredoc| heredoc.word.0);
    heredocs
}

/// Pair each grammar heredoc with the shell's reading of it, in source order.
/// A heredoc whose operator sits inside an earlier shell body is not a
/// heredoc at all; `keep_nested` decides whether to skip it (`true`, used when
/// planning a repair) or to treat it as a mismatch (`false`, `None`).
fn pair<'a>(
    source: &str,
    heredocs: &'a [TreeHeredoc],
    keep_nested: bool,
) -> Option<Vec<(&'a TreeHeredoc, ShellHeredoc)>> {
    let mut paired: Vec<(&TreeHeredoc, ShellHeredoc)> = Vec::new();
    for heredoc in heredocs {
        let previous = paired.last().map(|(_, shell)| shell);
        let nested = previous.is_some_and(|previous| {
            heredoc.word.0 >= previous.body_start && heredoc.word.0 < previous.after(source)
        });
        if nested {
            if keep_nested {
                continue;
            }
            return None;
        }
        let dash = operator_strips_tabs(source, heredoc.word.0)?;
        let (delimiter, quoted, word_end) = shell_word(source, heredoc.word.0)?;
        // The grammar must read the same delimiter word the shell reads.
        if delimiter.is_empty()
            || word_end != heredoc.word.1
            || grammar_word(&source[heredoc.word.0..heredoc.word.1]) != delimiter
        {
            return None;
        }
        let body_start = match previous {
            // A later heredoc on the same command line reads its body after
            // the previous heredoc's terminator.
            Some(previous) if heredoc.word.0 < previous.body_start => previous.after(source),
            _ => match heredoc.body_hint {
                Some(hint) => line_start(source, hint),
                None => source[word_end..].find('\n').map(|at| word_end + at + 1)?,
            },
        };
        if body_start <= heredoc.word.0 {
            return None;
        }
        let shell = shell_end(source, body_start, delimiter, dash, quoted)?;
        paired.push((heredoc, shell));
    }
    Some(paired)
}

fn heredocs_match_shell(source: &str, tree: &Tree) -> bool {
    let heredocs = tree_heredocs(tree);
    let Some(paired) = pair(source, &heredocs, false) else {
        return false;
    };
    paired.iter().all(|(heredoc, shell)| {
        let Some((end_start, end_end)) = heredoc.end else {
            return false;
        };
        let body_ok = heredoc.body_hint.is_some_and(|hint| {
            hint >= shell.body_start
                && source[shell.body_start..hint]
                    .bytes()
                    .all(|byte| byte.is_ascii_whitespace())
        });
        // The grammar's end token may include the stripped `<<-` tabs.
        body_ok
            && end_end == shell.end_line_end
            && end_start >= shell.end_line_start
            && end_start <= shell.end_word_start
    })
}

/// Bytes the grammar's end check skips at the start of a line.
fn grammar_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

/// A same-length copy of `source` in which no body line before the shell's
/// terminator still starts, after blanks, with the delimiter. `None` when the
/// shell end of some heredoc cannot be settled or a byte cannot be replaced
/// without changing how the body reads.
fn masked_source(source: &str, tree: &Tree) -> Option<String> {
    let heredocs = tree_heredocs(tree);
    let paired = pair(source, &heredocs, true)?;
    let mut bytes = source.as_bytes().to_vec();
    let mut changed = false;
    for (_, shell) in &paired {
        let delimiter = shell.delimiter.as_bytes();
        let mut at = shell.body_start;
        while at < shell.end_line_start {
            let line_end = source[at..].find('\n').map_or(source.len(), |o| at + o);
            let line = &source.as_bytes()[at..line_end];
            let blanks = line.iter().take_while(|byte| grammar_blank(**byte)).count();
            if line[blanks..].starts_with(delimiter) {
                let first = delimiter[0];
                // Only a letter, digit or underscore is plain text everywhere
                // in a body; replacing anything else could change quoting or
                // an expansion.
                if !(first.is_ascii_alphanumeric() || first == b'_') {
                    return None;
                }
                bytes[at + blanks] = if first == b'x' { b'y' } else { b'x' };
                changed = true;
            }
            at = line_end + 1;
        }
    }
    if !changed {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn line_start(source: &str, at: usize) -> usize {
    source[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// Whether the redirection operator before the delimiter word at `word` is
/// `<<-`; `None` when the text before the word is not a heredoc operator.
fn operator_strips_tabs(source: &str, word: usize) -> Option<bool> {
    let before = source[..word].trim_end_matches([' ', '\t']);
    if before.ends_with("<<-") {
        Some(true)
    } else if before.ends_with("<<") && !before.ends_with("<<<") {
        Some(false)
    } else {
        None
    }
}

/// The first line from `body_start` that the shell accepts as the terminator:
/// exactly the delimiter, after leading tabs for `<<-`. In an unquoted body a
/// line ending in an odd run of backslashes joins the next line, which then
/// cannot be the terminator. `None` when no line ends the body.
fn shell_end(
    source: &str,
    body_start: usize,
    delimiter: String,
    dash: bool,
    quoted: bool,
) -> Option<ShellHeredoc> {
    let mut at = body_start;
    let mut joined = false;
    while at < source.len() {
        let line_end = source[at..].find('\n').map_or(source.len(), |o| at + o);
        let line = &source[at..line_end];
        let tabs = if dash {
            line.len() - line.trim_start_matches('\t').len()
        } else {
            0
        };
        if !joined && line[tabs..] == delimiter {
            return Some(ShellHeredoc {
                delimiter,
                body_start,
                end_line_start: at,
                end_word_start: at + tabs,
                end_line_end: line_end,
            });
        }
        joined = !quoted && line.bytes().rev().take_while(|byte| *byte == b'\\').count() % 2 == 1;
        at = line_end + 1;
    }
    None
}

/// The delimiter word starting at `start` as the shell reads it: the word
/// with quotes removed, whether any part of it was quoted, and where it ends.
fn shell_word(source: &str, start: usize) -> Option<(String, bool, usize)> {
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = source[start..].char_indices().peekable();
    while let Some(&(offset, ch)) = chars.peek() {
        match ch {
            '\'' => {
                quoted = true;
                chars.next();
                loop {
                    let (_, ch) = chars.next()?;
                    if ch == '\'' {
                        break;
                    }
                    word.push(ch);
                }
            }
            '"' => {
                quoted = true;
                chars.next();
                loop {
                    let (_, ch) = chars.next()?;
                    match ch {
                        '"' => break,
                        '\\' => {
                            let (_, next) = chars.next()?;
                            if !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                                word.push('\\');
                            }
                            if next != '\n' {
                                word.push(next);
                            }
                        }
                        _ => word.push(ch),
                    }
                }
            }
            '\\' => {
                quoted = true;
                chars.next();
                let (_, next) = chars.next()?;
                if next != '\n' {
                    word.push(next);
                }
            }
            ch if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')') => {
                return Some((word, quoted, start + offset));
            }
            _ => {
                word.push(ch);
                chars.next();
            }
        }
    }
    Some((word, quoted, source.len()))
}

/// The delimiter the grammar takes from the `heredoc_start` text: one leading
/// quote runs to its closing quote, otherwise the word runs to whitespace,
/// and a backslash keeps the character after it.
fn grammar_word(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let quote = chars.next_if(|ch| matches!(ch, '\'' | '"'));
    let mut word = String::new();
    while let Some(ch) = chars.next() {
        let stop = match quote {
            Some(quote) => ch == quote || ch == '\r' || ch == '\n',
            None => ch.is_whitespace(),
        };
        if stop {
            break;
        }
        if ch == '\\' {
            match chars.next() {
                Some(next) => word.push(next),
                None => break,
            }
        } else {
            word.push(ch);
        }
    }
    word
}

#[cfg(test)]
#[path = "heredoc_tests.rs"]
mod tests;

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
//! shell's rule, and refuses input whose heredocs it cannot read exactly:
//! - a delimiter word other than letters, digits, `_`, `-` and `.`, bare,
//!   wrapped whole in one kind of quote, or after one backslash (no `$`,
//!   backtick, brace, bracket or other expansion syntax);
//! - an unquoted body with a backtick (bash runs it as a command, the grammar
//!   reads it as text), or with a backslash-newline that changes which line
//!   ends the body (bash joins the lines before looking for the terminator)
//!   or that follows a `$`;
//! - a heredoc inside a backtick substitution (bash ends the substitution at
//!   the next backtick, even one inside the body);
//! - a heredoc inside `$(…)`, `<(…)` or `>(…)` with any body line that
//!   starts with the delimiter but is not the terminator (bash 5.2 ends the
//!   body there when a `)` follows, and runs the rest of the line as code);
//! - a heredoc line whose text after the delimiter leaves a quote, a
//!   substitution or a line continuation open, so the body would start
//!   later than the next line.
//!
//! When the tree still disagrees with the shell, and only when the input is
//! plain (every delimiter is letters, digits and `_`, and the command has no
//! carriage return, vertical tab, form feed or non-ASCII whitespace), it
//! makes a same-length copy of the command in which each body line the
//! grammar would wrongly take as the end has its first delimiter byte
//! replaced by a different letter, and parses that copy once. Masking a
//! quoted body is safe because it is literal. In unquoted bodies only plain
//! parameter lookups are allowed: ASCII names, positional digits, and the
//! one-byte special parameters (`$#`, `$?`, `$$`, `$!`, `$@`, `$*`, `$-`),
//! with or without braces. Braced positional parameters may have multiple
//! digits. None can span a line, so masking a delimiter prefix cannot change
//! a lookup.
//!
//! Masking still refuses backticks and `$(` (command substitutions), `$((`
//! and `$[` (arithmetic evaluation), and backslashes (escaping and line
//! joining can change the terminator or introduce an expansion). Braced
//! operators can evaluate another expression, and indirect lookups and array
//! subscripts can evaluate indexes as arithmetic. None of those forms is
//! allowed. Dollar-prefixed quoting (`$'` and `$"`) and dangling or unknown
//! dollar forms are refused rather than guessing how the shell reads them.
//!
//! Node byte ranges are identical in both strings, so callers keep reading
//! text from the original command. If the second tree still disagrees, or a
//! heredoc's end cannot be settled at all (no terminator line, a delimiter
//! the grammar reads differently), parsing reports failure and the permission
//! scanner fails closed.
//!
//! [`parse_checked`] also refuses a `${…}` expansion holding a substitution
//! the grammar did not parse, or a backtick substitution holding an escaped
//! backtick or `$` that bash unescapes (see `substitutions_visible`), and a
//! tree that leaves part of a word outside every token (see
//! `super::parse_coverage`), after one reparse that repairs a dropped `-`
//! argument before a redirect.

use std::collections::HashSet;

use tree_sitter::{Node, Parser, Tree};

#[path = "heredoc_opener.rs"]
pub(super) mod opener;

/// Parse `command` with tree-sitter-bash and return the tree only when it has
/// no syntax errors, every heredoc ends where the shell ends it, no `${…}`
/// holds a substitution the grammar did not parse, and every byte that is
/// not a blank or a line continuation lies inside a token.
pub(super) fn parse_checked(command: &str) -> Option<Tree> {
    use super::parse_coverage::{dashes_before_redirects, every_byte_parsed};
    let mut tree = parse_heredocs_checked(command, &[])?;
    if !every_byte_parsed(command, &tree) {
        // A lone `-` argument before a redirect is the one dropped word the
        // grammar reads correctly once it is spelled as another word.
        let dashes = dashes_before_redirects(command, &tree)?;
        tree = parse_heredocs_checked(command, &dashes)?;
        if !every_byte_parsed(command, &tree) {
            return None;
        }
    }
    substitutions_visible(command, &tree).then_some(tree)
}

/// The tree when it has no syntax errors and every heredoc ends where the
/// shell ends it. The grammar parses a same-length copy of `command` with
/// `_` at each offset in `dashes`.
fn parse_heredocs_checked(command: &str, dashes: &[usize]) -> Option<Tree> {
    let tree = parse_patched(command, dashes)?;
    if !command.contains("<<") {
        return (!tree.root_node().has_error()).then_some(tree);
    }
    if !tree.root_node().has_error() && heredocs_match_shell(command, &tree) {
        return Some(tree);
    }
    // The grammar's mistakes can also break the parse (a false end leaves the
    // rest of the body as shell syntax), so repair from the first tree even
    // when it has errors. Repair only input whose every byte the shell model
    // reads exactly; one repaired parse only, and anything still wrong fails.
    if !plain_source(command) || !plain_delimiters(command, &tree) {
        return None;
    }
    let masked = masked_source(command, &tree)?;
    let tree = parse_patched(&masked, dashes)?;
    (!tree.root_node().has_error()
        && plain_delimiters(command, &tree)
        && heredocs_match_shell(command, &tree))
    .then_some(tree)
}

/// The grammar's own parse with no heredoc check: any tree without syntax
/// errors and no deeper than [`MAX_TREE_DEPTH`]. Only for best-effort guards
/// that would otherwise skip a command the checked parse refuses; the
/// permission scanner must not use it.
pub(super) fn parse_unchecked(command: &str) -> Option<Tree> {
    let tree = parse(command)?;
    (!tree.root_node().has_error()).then_some(tree)
}

/// [`parse`] of a copy of `source` with `_` at each offset in `dashes`, each
/// of which holds the ASCII `-`, so the copy keeps every byte offset.
fn parse_patched(source: &str, dashes: &[usize]) -> Option<Tree> {
    if dashes.is_empty() {
        return parse(source);
    }
    let mut bytes = source.as_bytes().to_vec();
    for &at in dashes {
        if bytes.get(at) != Some(&b'-') {
            return None;
        }
        bytes[at] = b'_';
    }
    parse(std::str::from_utf8(&bytes).ok()?)
}

fn parse(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    within_depth(&tree).then_some(tree)
}

/// Deepest node, counted in levels below the root, that a parse may have.
/// The permission scanner and the runon walker read the tree recursively,
/// and nesting a few hundred substitutions or subshells overflows a 2 MiB
/// thread stack. A deeper tree is refused like a syntax error: the scanner
/// fails closed and the best-effort guards skip the command.
///
/// Measured on a 2 MiB thread in a debug build with no cap, the runon
/// directory walker and write guard are the first to overflow: at a tree
/// depth of 462 (459 nested subshells; nested `$(` add three levels each
/// and overflow later, near a depth of 670). The cap keeps about twice that margin while
/// still accepting long `&&` lists, which nest one level per operator.
pub(super) const MAX_TREE_DEPTH: usize = 224;

/// Whether no node of `tree` sits more than [`MAX_TREE_DEPTH`] levels below
/// the root, measured without recursion.
fn within_depth(tree: &Tree) -> bool {
    let mut cursor = tree.walk();
    let mut depth = 0usize;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > MAX_TREE_DEPTH {
                return false;
            }
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return true;
            }
            depth -= 1;
        }
    }
}

/// Every node of the tree under `root`, parents before children, walked
/// without recursion.
pub(super) fn preorder(root: Node<'_>) -> Vec<Node<'_>> {
    let mut nodes = Vec::new();
    let mut cursor = root.walk();
    loop {
        nodes.push(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return nodes;
            }
        }
    }
}

/// Whether every `$(`, `<(`, `>(` and backtick inside a `${…}` expansion is
/// where the grammar placed a substitution node. Bash runs substitutions the
/// grammar reads as plain text there: in a `#` or `%` pattern, and inside
/// single quotes in a default value in a heredoc body or a double-quoted
/// string. The command in such a substitution would never reach its rules.
///
/// A `$((` that closes with an adjacent `))` needs no node: it is
/// arithmetic, not a command substitution. The bytes inside it are still
/// checked by the same rule, so a `$(` or backtick nested in the arithmetic
/// still needs its node.
///
/// A backtick after an odd number of backslashes needs no node either: it is
/// a literal character outside a backtick substitution. Inside one, any
/// backslash makes the line unreadable: see [`backtick_bodies_plain`].
fn substitutions_visible(source: &str, tree: &Tree) -> bool {
    let nodes = preorder(tree.root_node());
    let mut opens = HashSet::new();
    let mut backticks = HashSet::new();
    for node in &nodes {
        match node.kind() {
            "command_substitution" if is_backtick_substitution(*node) => {
                backticks.insert(node.start_byte());
                backticks.insert(node.end_byte().saturating_sub(1));
            }
            "command_substitution" | "process_substitution" => {
                opens.insert(node.start_byte());
            }
            _ => {}
        }
    }
    backtick_bodies_plain(source, &nodes)
        && nodes
            .iter()
            .filter(|node| node.kind() == "expansion")
            .all(|node| {
                let start = node.start_byte();
                let text = &source.as_bytes()[start..node.end_byte()];
                (0..text.len()).all(|at| match &text[at..] {
                    [b'$' | b'<' | b'>', b'(', ..] if opens.contains(&(start + at)) => true,
                    [b'$', b'(', b'(', inside @ ..] => closes_as_arithmetic(inside),
                    [b'$' | b'<' | b'>', b'(', ..] => false,
                    [b'`', ..] => {
                        backticks.contains(&(start + at)) || odd_backslashes_before(text, at)
                    }
                    _ => true,
                })
            })
}

/// Whether every backtick substitution in `nodes` has a body the grammar
/// reads the way bash does.
///
/// Bash closes a backtick substitution at the first unescaped backtick,
/// even inside quotes, then removes one level of backslashes before
/// `` ` ``, `$` and `\` and parses the result as a command. The grammar
/// does neither, so a quote, a backslash or a newline in the body can make
/// it read a command bash runs as quoted text. Rather than model that
/// unescaping, accept only bodies without any of those bytes, and require
/// the grammar to close the substitution at the same backtick bash does.
fn backtick_bodies_plain(source: &str, nodes: &[Node<'_>]) -> bool {
    nodes
        .iter()
        .filter(|node| is_backtick_substitution(**node))
        .all(|node| {
            let tail = &source.as_bytes()[node.start_byte() + 1..node.end_byte()];
            // With no backslash before it, the first backtick cannot be
            // escaped, so it is where bash closes the substitution.
            tail.iter()
                .position(|byte| matches!(byte, b'`' | b'\\' | b'\'' | b'"' | b'\n'))
                .is_some_and(|at| tail[at] == b'`' && at + 1 == tail.len())
        })
}

fn is_backtick_substitution(node: Node<'_>) -> bool {
    node.kind() == "command_substitution" && node.child(0).is_some_and(|open| open.kind() == "`")
}

/// Whether the text after a `$((` closes it with an adjacent `))` at the
/// matching depth, which makes it arithmetic for bash rather than a command
/// substitution holding a subshell. A quote, backslash or backtick before
/// that point answers no: bash skips quoted and backtick-wrapped parentheses
/// when matching, and this count does not, so such text is left to the
/// substitution rule (and fails closed without a node).
fn closes_as_arithmetic(inside: &[u8]) -> bool {
    let mut depth = 0usize;
    for (at, byte) in inside.iter().enumerate() {
        match byte {
            b'\'' | b'"' | b'\\' | b'`' => return false,
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            b')' => return inside.get(at + 1) == Some(&b')'),
            _ => {}
        }
    }
    false
}

/// Whether the byte at `at` follows an odd run of backslashes, so the last
/// of them escapes it.
fn odd_backslashes_before(text: &[u8], at: usize) -> bool {
    backslashes_before(text, at) % 2 == 1
}

/// The number of backslashes directly before the byte at `at`.
fn backslashes_before(text: &[u8], at: usize) -> usize {
    text[..at]
        .iter()
        .rev()
        .take_while(|byte| **byte == b'\\')
        .count()
}

/// Whether every byte of `source` is one the shell model handles exactly:
/// no carriage return, vertical tab, form feed or non-ASCII whitespace.
fn plain_source(source: &str) -> bool {
    !source
        .chars()
        .any(|ch| matches!(ch, '\r' | '\x0b' | '\x0c') || (!ch.is_ascii() && ch.is_whitespace()))
}

/// Whether every heredoc in `tree` has a delimiter of only letters, digits
/// and `_`, the only delimiters masking may rewrite.
fn plain_delimiters(source: &str, tree: &Tree) -> bool {
    tree_heredocs(tree).iter().all(|heredoc| {
        delimiter_shape(&source[heredoc.word.0..heredoc.word.1], |byte| {
            byte.is_ascii_alphanumeric() || byte == b'_'
        })
    })
}

/// Whether the raw delimiter word is `W`, `'W'`, `"W"` or `\W`, where `W` is
/// not empty, starts with a letter, digit or `_`, and has only bytes `inner`
/// accepts. These are the shapes in which the shell's delimiter is exactly
/// `W` with no expansion syntax at all.
fn delimiter_shape(raw: &str, inner: impl Fn(u8) -> bool) -> bool {
    let word = if let Some(rest) = raw.strip_prefix('\\') {
        rest
    } else if raw.len() >= 2
        && ((raw.starts_with('\'') && raw.ends_with('\''))
            || (raw.starts_with('"') && raw.ends_with('"')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    };
    word.bytes()
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric() || first == b'_')
        && word.bytes().all(inner)
}

/// One `heredoc_start` node as the grammar placed it.
struct TreeHeredoc {
    /// Byte range of the delimiter word.
    word: (usize, usize),
    /// Where the grammar's body (or, for an empty body, its end) begins.
    body_hint: Option<usize>,
    /// Byte range of the grammar's `heredoc_end` node.
    end: Option<(usize, usize)>,
    /// Whether the heredoc sits inside a backtick command substitution.
    in_backticks: bool,
    /// Whether the heredoc sits inside a `$(…)`, `<(…)` or `>(…)`.
    in_substitution: bool,
}

/// Where the shell finds one heredoc's body and terminator.
#[derive(PartialEq, Eq)]
struct ShellHeredoc {
    /// Delimiter after quote removal.
    delimiter: String,
    /// Whether any part of the delimiter word was quoted, which makes the
    /// body plain text with no expansions.
    quoted: bool,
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

/// The grammar's reading of one `heredoc_start` node.
fn tree_heredoc(node: Node<'_>) -> TreeHeredoc {
    let (in_backticks, in_substitution) = enclosing_substitutions(node);
    let mut heredoc = TreeHeredoc {
        word: (node.start_byte(), node.end_byte()),
        body_hint: None,
        end: None,
        in_backticks,
        in_substitution,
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
    heredoc
}

/// Whether `node` sits inside a backtick command substitution, and whether it
/// sits inside any other command or process substitution.
fn enclosing_substitutions(node: Node<'_>) -> (bool, bool) {
    let (mut backticks, mut other) = (false, false);
    let mut ancestor = node.parent();
    while let Some(current) = ancestor {
        match current.kind() {
            "command_substitution" if current.child(0).is_some_and(|open| open.kind() == "`") => {
                backticks = true;
            }
            "command_substitution" | "process_substitution" => other = true,
            _ => {}
        }
        ancestor = current.parent();
    }
    (backticks, other)
}

fn tree_heredocs(tree: &Tree) -> Vec<TreeHeredoc> {
    let mut heredocs: Vec<TreeHeredoc> = preorder(tree.root_node())
        .into_iter()
        .filter(|node| node.kind() == "heredoc_start")
        .map(tree_heredoc)
        .collect();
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
        // Paired bodies are disjoint and in source order, so the only body
        // that can contain this operator is the last one starting before it.
        let containing = paired.partition_point(|(_, shell)| shell.body_start <= heredoc.word.0);
        let nested = containing > 0 && heredoc.word.0 < paired[containing - 1].1.after(source);
        if nested {
            if keep_nested {
                continue;
            }
            return None;
        }
        if heredoc.in_backticks {
            return None;
        }
        let dash = operator_strips_tabs(source, heredoc.word.0)?;
        let (delimiter, quoted, word_end) = shell_word(source, heredoc.word.0)?;
        // The grammar must read the same delimiter word the shell reads, and
        // that word must have no expansion syntax the model could misread.
        if word_end != heredoc.word.1
            || grammar_word(&source[heredoc.word.0..heredoc.word.1]) != delimiter
            || !delimiter_shape(&source[heredoc.word.0..word_end], |byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
            })
        {
            return None;
        }
        let body_start = match previous {
            // A later heredoc on the same command line reads its body after
            // the previous heredoc's terminator.
            Some(previous) if heredoc.word.0 < previous.body_start => previous.after(source),
            // Otherwise the body starts on the next line, provided the rest
            // of this line ends there for the shell.
            _ => {
                let newline = word_end + source[word_end..].find('\n')?;
                if !line_rest_closes(&source[word_end..newline]) {
                    return None;
                }
                newline + 1
            }
        };
        if body_start <= heredoc.word.0 {
            return None;
        }
        let shell = shell_end(source, body_start, delimiter, dash, quoted)?;
        // Inside a substitution, bash 5.2 ends the body at a line that only
        // starts with the delimiter when a `)` follows, and reads the rest of
        // that line as code. Only a body whose one delimiter line is the
        // exact terminator reads the same both ways.
        if heredoc.in_substitution && !prefix_lines(source, &shell).is_empty() {
            return None;
        }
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

/// Where the delimiter starts on each body line before the shell's
/// terminator that still starts, after blanks, with the delimiter: the lines
/// the grammar would wrongly take as the end.
fn prefix_lines(source: &str, shell: &ShellHeredoc) -> Vec<usize> {
    let delimiter = shell.delimiter.as_bytes();
    let mut found = Vec::new();
    let mut at = shell.body_start;
    while at < shell.end_line_start {
        let line_end = source[at..].find('\n').map_or(source.len(), |o| at + o);
        let line = &source.as_bytes()[at..line_end];
        let blanks = line.iter().take_while(|byte| grammar_blank(**byte)).count();
        if line[blanks..].starts_with(delimiter) {
            found.push(at + blanks);
        }
        at = line_end + 1;
    }
    found
}

/// The bytes after one plain parameter lookup, starting just after its `$`.
fn after_plain_parameter(mut bytes: &[u8]) -> Option<&[u8]> {
    let braced = bytes.first() == Some(&b'{');
    if braced {
        bytes = &bytes[1..];
    }
    let (&first, rest) = bytes.split_first()?;
    let tail_len = match first {
        b'a'..=b'z' | b'A'..=b'Z' | b'_' => rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
            .count(),
        b'0'..=b'9' if braced => rest.iter().take_while(|byte| byte.is_ascii_digit()).count(),
        b'0'..=b'9' | b'#' | b'?' | b'$' | b'!' | b'@' | b'*' | b'-' => 0,
        _ => return None,
    };
    let after = &rest[tail_len..];
    if braced {
        after.strip_prefix(b"}")
    } else {
        Some(after)
    }
}

fn maskable_unquoted_body(mut body: &[u8]) -> bool {
    while let Some((&byte, rest)) = body.split_first() {
        body = match byte {
            b'`' | b'\\' => return false,
            b'$' => match after_plain_parameter(rest) {
                Some(after) => after,
                None => return false,
            },
            _ => rest,
        };
    }
    true
}

/// A same-length copy of `source` in which no body line before the shell's
/// terminator still starts, after blanks, with the delimiter. `None` when the
/// shell end of some heredoc cannot be settled, or when a body to change may
/// contain anything beyond literal text and plain parameter lookups. Changing
/// `else` to `xlse` inside a command substitution, for example, would hide a
/// shell keyword from the parser.
fn masked_source(source: &str, tree: &Tree) -> Option<String> {
    let heredocs = tree_heredocs(tree);
    let paired = pair(source, &heredocs, true)?;
    let mut bytes = source.as_bytes().to_vec();
    let mut changed = false;
    for (_, shell) in &paired {
        let lines = prefix_lines(source, shell);
        if lines.is_empty() {
            continue;
        }
        let body = &source[shell.body_start..shell.end_line_start];
        if !shell.quoted && !maskable_unquoted_body(body.as_bytes()) {
            return None;
        }
        let first = shell.delimiter.as_bytes()[0];
        // Only a letter, digit or underscore is plain text everywhere in a
        // body; replacing anything else could change quoting.
        if !(first.is_ascii_alphanumeric() || first == b'_') {
            return None;
        }
        for at in lines {
            bytes[at] = if first == b'x' { b'y' } else { b'x' };
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Whether the text after a heredoc's delimiter word, up to the next newline,
/// leaves nothing open that would carry the command line past that newline:
/// no unclosed quote and no trailing backslash. Substitutions (`$(`, `$[`,
/// backticks, `<(`, `>(`), `$'…'` quoting and any `${…}` other than
/// `${NAME}` are refused outright rather than parsed, so the quote tracking
/// here stays exact. An unquoted `#` after a space or tab starts a comment
/// that runs to the newline, so quotes inside it do not count.
fn line_rest_closes(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let mut quote: Option<u8> = None;
    // Whether the previous byte was an unquoted, unescaped space or tab, so
    // the current byte starts a word.
    let mut word_start = false;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let next = bytes.get(at + 1).copied();
        let starts_word = word_start;
        word_start = quote.is_none() && matches!(byte, b' ' | b'\t');
        match (quote, byte) {
            (Some(b'\''), b'\'') => quote = None,
            (Some(b'\''), _) => {}
            // A backslash quotes the next byte; at the end it would join the
            // next line.
            (_, b'\\') => {
                if next.is_none() {
                    return false;
                }
                at += 1;
            }
            (_, b'`') => return false,
            (_, b'$') => match next {
                Some(b'(' | b'[' | b'\'') => return false,
                Some(b'{') => {
                    let name = bytes[at + 2..]
                        .iter()
                        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                        .count();
                    if name == 0 || bytes.get(at + 2 + name) != Some(&b'}') {
                        return false;
                    }
                    at += 2 + name;
                }
                _ => {}
            },
            (Some(b'"'), b'"') => quote = None,
            (Some(_), _) => {}
            (None, b'<' | b'>') if next == Some(b'(') => return false,
            (None, b'#') if starts_word => return true,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, _) => {}
        }
        at += 1;
    }
    quote.is_none()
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
/// exactly the delimiter, after leading tabs for `<<-`. `None` when no line
/// ends the body, or when an unquoted body before the terminator has a
/// backtick (a command bash runs).
///
/// In an unquoted body bash removes each backslash-newline before comparing,
/// so it compares logical lines, while the grammar compares physical lines.
/// The end is accepted only when both comparisons pick the same line; when
/// they disagree, or a join would put a `$` right before the next line's
/// text (`$\` then `(cmd)` is `$(cmd)` to bash but plain text to the
/// grammar), the answer is `None`.
fn shell_end(
    source: &str,
    body_start: usize,
    delimiter: String,
    dash: bool,
    quoted: bool,
) -> Option<ShellHeredoc> {
    let physical = terminator_line(source, body_start, &delimiter, dash, false)?;
    let (end_line_start, end_word_start, end_line_end) = physical;
    if !quoted
        && (source[body_start..end_line_start].contains('`')
            || terminator_line(source, body_start, &delimiter, dash, true)? != physical)
    {
        return None;
    }
    Some(ShellHeredoc {
        delimiter,
        quoted,
        body_start,
        end_line_start,
        end_word_start,
        end_line_end,
    })
}

/// Start of the first line from `body_start` equal to the delimiter (after
/// leading tabs for `<<-`), where the delimiter starts on it, and where the
/// line ends. With `join`, a line ending in an odd run of backslashes
/// continues on the next line without the last backslash, as bash reads an
/// unquoted body (an even run is escaped backslashes and joins nothing);
/// such a join right after a `$` answers `None`.
fn terminator_line(
    source: &str,
    body_start: usize,
    delimiter: &str,
    dash: bool,
    join: bool,
) -> Option<(usize, usize, usize)> {
    let mut at = body_start;
    while at < source.len() {
        let start = at;
        let mut logical = String::new();
        let line_end = loop {
            let end = source[at..].find('\n').map_or(source.len(), |o| at + o);
            let line = &source[at..end];
            let kept = line.trim_end_matches('\\');
            if join && end < source.len() && (line.len() - kept.len()) % 2 == 1 {
                if kept.ends_with('$') {
                    return None;
                }
                logical.push_str(&line[..line.len() - 1]);
                at = end + 1;
                continue;
            }
            logical.push_str(line);
            break end;
        };
        let tabs = if dash {
            logical.len() - logical.trim_start_matches('\t').len()
        } else {
            0
        };
        if logical[tabs..] == *delimiter {
            return Some((start, start + tabs, line_end));
        }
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
            // Bash ends a word only at these bytes; a carriage return,
            // vertical tab or form feed stays part of the delimiter.
            ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')' => {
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

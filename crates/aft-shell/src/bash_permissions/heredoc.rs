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
//! [`parse_checked`] also checks the boundaries of quoted strings and
//! expansions (see [`token_boundaries_match`]), and refuses a tree that
//! leaves part of a word outside every token (see `super::parse_coverage`),
//! after one reparse that repairs a dropped `-` argument before a redirect.

use tree_sitter::{Node, Tree};

#[path = "heredoc_opener.rs"]
pub(super) mod opener;

/// Parse `command` with tree-sitter-bash and return the tree only when it has
/// no syntax errors, the checked token boundaries match the shell's, and
/// every byte outside a token is a blank or a safe line continuation.
pub(super) fn parse_checked(command: &str) -> Option<Tree> {
    let mut copy = command.to_owned();
    let mut lookups = Vec::new();
    loop {
        let tree = parse_uncut(command, &copy)?;
        if super::scan_limit::expired() {
            return None;
        }
        let nodes = preorder(tree.root_node());
        let cuts: Vec<_> = nodes
            .iter()
            .filter(|node| cuts_word(**node))
            .map(|node| node.start_byte())
            .collect();
        let joins: Vec<_> = if copy.contains('\n') {
            let heredocs = heredoc_ranges(&nodes);
            nodes
                .iter()
                .flat_map(|node| joined_lines(*node, &copy))
                .filter(|&at| !belongs_to_heredoc(&copy, &heredocs, at))
                .collect()
        } else {
            Vec::new()
        };
        if cuts.is_empty() && joins.is_empty() {
            return lookups
                .iter()
                .all(|lookup| is_lookup(&tree, lookup))
                .then_some(tree);
        }
        // Each repair takes a newline, a `\`, a digit or `?` as a name, or a
        // byte behind a name out of the copy and puts none back, so the loop
        // ends.
        for at in joins {
            copy.replace_range(at..at + 1, ";");
        }
        for at in cuts {
            if copy[..at].ends_with('$') {
                let (lookup, repair) = cut_lookup(&copy, at)?;
                match repair {
                    LookupRepair::Name => copy.replace_range(at..at + 1, "n"),
                    LookupRepair::TextBehind => copy.replace_range(lookup.end..lookup.end + 1, "%"),
                }
                lookups.push(lookup);
                continue;
            }
            let escaped = copy[at..].strip_prefix('\\')?.chars().next()?;
            let length = 1 + escaped.len_utf8();
            if escaped == '\n' {
                return None;
            }
            copy.replace_range(at..at + length, &"_".repeat(length));
        }
    }
}

/// The newlines that `node`, a simple command, holds between its words. The
/// shell ends the command at the first of them. After a pipeline of three or
/// more stages the grammar reads on, and takes the next line's command for
/// arguments. With `;` in place of the newline it reads two commands.
fn joined_lines(node: Node<'_>, source: &str) -> Vec<usize> {
    if node.kind() != "command" {
        return Vec::new();
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children
        .windows(2)
        .filter(|pair| pair[0].kind() != "comment")
        .filter_map(|pair| {
            let gap = source.get(pair[0].end_byte()..pair[1].start_byte())?;
            // Anything but blanks before the newline may be a `\` that
            // joins the lines.
            let blanks = gap.len() - gap.trim_start_matches([' ', '\t']).len();
            gap[blanks..]
                .starts_with('\n')
                .then_some(pair[0].end_byte() + blanks)
        })
        .collect()
}

/// From the operator to the terminator of each heredoc in the tree, in order.
fn heredoc_ranges(nodes: &[Node<'_>]) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<_> = nodes
        .iter()
        .filter(|node| node.kind() == "heredoc_redirect")
        .map(|node| node.byte_range())
        .collect();
    ranges.sort_by_key(|range| range.start);
    ranges
}

/// Whether the newline at `at` ends a line that opens a heredoc, so that the
/// body starts behind it, or stands in a heredoc or right behind its
/// terminator.
fn belongs_to_heredoc(source: &str, heredocs: &[std::ops::Range<usize>], at: usize) -> bool {
    let line = source[..at].rfind('\n').map_or(0, |newline| newline + 1);
    let opened_before = heredocs.partition_point(|heredoc| heredoc.start <= at);
    // Heredocs don't overlap in part: they stand apart or one in the other.
    heredocs[..opened_before]
        .iter()
        .any(|heredoc| heredoc.start >= line || at <= heredoc.end)
}

/// What makes the grammar read a lookup that it cut from its word as part of
/// that word.
enum LookupRepair {
    /// A letter in place of a digit or `?`.
    Name,
    /// `%` in place of the byte behind the name.
    TextBehind,
}

/// The `$name` whose name starts at `at`, and its repair. After another
/// expansion in the same word the grammar ends the word at this `$` when the
/// name is a digit or `?`, or when plain text follows the name: it reads
/// `name.log` as the next word.
fn cut_lookup(source: &str, at: usize) -> Option<(std::ops::Range<usize>, LookupRepair)> {
    let bytes = source.as_bytes();
    // `$$` is a lookup of its own, and `\$` is text.
    if at < 2 || matches!(bytes[at - 2], b'$' | b'\\') {
        return None;
    }
    // The shell takes one digit only: `$12` is `$1` and the text `2`. With a
    // letter for the digit the grammar reads one name there, and `is_lookup`
    // refuses that tree.
    if bytes[at].is_ascii_digit() || bytes[at] == b'?' {
        return Some((at - 1..at + 1, LookupRepair::Name));
    }
    let name = bytes[at..]
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count();
    let end = at + name;
    let is_text = matches!(
        bytes.get(end),
        Some(
            b'.' | b'/'
                | b'-'
                | b':'
                | b','
                | b'@'
                | b'+'
                | b'='
                | b'*'
                | b'?'
                | b'~'
                | b'!'
                | b'^'
        )
    );
    (name > 0 && is_text).then_some((at - 1..end, LookupRepair::TextBehind))
}

fn is_lookup(tree: &Tree, range: &std::ops::Range<usize>) -> bool {
    tree.root_node()
        .descendant_for_byte_range(range.start, range.end)
        .is_some_and(|node| node.kind() == "simple_expansion" && node.byte_range() == *range)
}

/// [`parse_checked`] for a `copy` of `command` with some bytes replaced, which
/// may still have words cut in two.
fn parse_uncut(command: &str, copy: &str) -> Option<Tree> {
    use super::parse_coverage::{dashes_before_redirects, every_byte_parsed};
    if copy != command {
        let tree = parse_heredocs_checked(copy, &[])?;
        return (every_byte_parsed(copy, &tree) && token_boundaries_match(copy, &tree))
            .then_some(tree);
    }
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
    token_boundaries_match(command, &tree).then_some(tree)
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

pub(super) fn parse(source: &str) -> Option<Tree> {
    let tree = super::scan_limit::parse(source, &tree_sitter_bash::LANGUAGE.into())?;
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
                super::scan_report::note(super::scan_report::Reason::TooComplex, None);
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
    super::scan_report::checkpoint();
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

/// Whether every token ends where bash ends it. tree-sitter-bash decides
/// some token ends by rules bash does not share; when the two disagree,
/// bash runs commands that sit inside one grammar token. Each check rescans
/// the token's bytes in `source` (the tree may come from a repaired copy)
/// with bash's rule, or accepts only a subset for which the rule is known
/// to agree, including when the shell might be bash 3.2.
fn token_boundaries_match(source: &str, tree: &Tree) -> bool {
    let bytes = source.as_bytes();
    // A parent is visited before its children, so these hold the end of the
    // outermost substitution and of the plain double-quoted string being
    // walked.
    let mut substitution_end = 0;
    let mut plain_quote_end = 0;
    preorder(tree.root_node()).into_iter().all(|node| {
        let text = &bytes[node.byte_range()];
        let inside_substitution = node.start_byte() < substitution_end;
        if inside_substitution {
            let in_plain_quotes = node.start_byte() < plain_quote_end;
            if node.kind() == "string" && plain_double_quoted(node, text) {
                plain_quote_end = node.end_byte();
            } else if !counted_like_bash_3_2(node, text, in_plain_quotes) {
                return false;
            }
        }
        match node.kind() {
            // Bash joins lines even inside double quotes, before it reads
            // an expansion. A leaf-only check would miss joins between parts.
            "string" | "translated_string" => !has_line_continuation(text),
            "ansi_c_string" => ansi_c_ends_at_quote(text),
            "expansion" => plain_expansion_ends_at_brace(text),
            "command_substitution" if node.child(0).is_some_and(|open| open.kind() == "`") => {
                backtick_ends_at_close(text)
            }
            "command_substitution" | "process_substitution" => {
                if !inside_substitution {
                    substitution_end = node.end_byte();
                }
                true
            }
            "extglob_pattern" | "regex" => {
                // Inside `${…}` the expansion's own rule above applies.
                node.parent()
                    .is_some_and(|parent| parent.kind() == "expansion")
                    || plain_pattern_ends_at_boundary(node, source)
            }
            // A hash starts a comment only at the start of a shell word.
            // The grammar can emit a comment after a word byte such as `]`
            // or `}`, where the shell instead reads the hash as word text.
            "comment" => {
                node.start_byte() == 0
                    || matches!(
                        bytes[node.start_byte() - 1],
                        b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
                    )
            }
            // Single quotes do not join lines. Heredoc text has its own
            // continuation check when matching its end.
            "raw_string" | "heredoc_body" | "heredoc_content" => true,
            // Coverage does not check inside leaves or across their ends.
            _ if node.child_count() == 0 => {
                !has_line_continuation(text)
                    && !(text.ends_with(b"\\") && bytes.get(node.end_byte()) == Some(&b'\n'))
            }
            _ => true,
        }
    })
}

/// Whether `node` is the rest of a word that the grammar already ended. It
/// reads `'a.m'\d` as the two words `'a.m'` and `\d`, where the shell
/// passes the one word `a.md`. With two plain letters in place of the `\d`
/// it reads one word too.
fn cuts_word(node: Node<'_>) -> bool {
    let word = |node: Node<'_>| {
        matches!(
            node.kind(),
            "ansi_c_string"
                | "brace_expression"
                | "command_name"
                | "command_substitution"
                | "concatenation"
                | "expansion"
                | "number"
                | "process_substitution"
                | "raw_string"
                | "simple_expansion"
                | "string"
                | "translated_string"
                | "variable_assignment"
                | "word"
        )
    };
    word(node)
        && node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                "array"
                    | "command"
                    | "declaration_command"
                    | "file_redirect"
                    | "for_statement"
                    | "redirected_statement"
                    | "unset_command"
                    | "variable_assignments"
            )
        })
        && node
            .prev_sibling()
            .is_some_and(|before| word(before) && before.end_byte() == node.start_byte())
}

/// Whether a node inside a `$(…)`, `<(…)` or `>(…)` leaves the end of that
/// substitution where the grammar puts it for bash 3.2 too. Bash 3.2, the
/// default bash on macOS, finds that end by counting parentheses outside
/// quotes instead of parsing the body, and the launch shell's version is
/// unknown. Its counting reads a `case` pattern's `)` as the close and
/// starts comments at different hashes than the grammar. It reads plain
/// single quotes and plain double quotes as the grammar does, so a `)` or `#`
/// is accepted only inside those; any other quoting around one is refused.
/// A plain double-quoted string never reaches this check; its parts arrive
/// with `in_plain_quotes` set. Heredoc bodies are checked where heredocs
/// are matched with the shell.
fn counted_like_bash_3_2(node: Node<'_>, text: &[u8], in_plain_quotes: bool) -> bool {
    let counted = |text: &[u8]| !text.iter().any(|byte| matches!(byte, b')' | b'#'));
    match node.kind() {
        "case_statement" => false,
        "raw_string" => true,
        "string" | "translated_string" | "ansi_c_string" => counted(text),
        "command_substitution" if text.starts_with(b"`") => counted(text),
        _ if node.child_count() == 0 => in_plain_quotes || !text.contains(&b'#'),
        _ => true,
    }
}

/// A `"…"` with no backslash and no expansion other than `$name`.
fn plain_double_quoted(node: Node<'_>, text: &[u8]) -> bool {
    let mut cursor = node.walk();
    let plain = !text.contains(&b'\\')
        && node
            .named_children(&mut cursor)
            .all(|part| match part.kind() {
                "string_content" => true,
                "simple_expansion" => {
                    part.named_child_count() == 1
                        && part
                            .named_child(0)
                            .is_some_and(|name| name.kind() == "variable_name")
                }
                _ => false,
            });
    plain
}

/// Whether a `case` or `[[ ]]` pattern token is one bash reads as exactly
/// the same word. The grammar reads these tokens without quote state and
/// counts brackets and parentheses, so accept only text with no quote,
/// backslash, blank, comment start, grouping or operator byte. Bash then ends
/// the word only at the blank or `)`/`|` after the token. A `]]` that bash
/// could take as the end of a test would need a blank before it, so the
/// remaining brackets cannot move it. Require that delimiter next, which
/// also refuses a token the grammar ended early at a loose bracket.
fn plain_pattern_ends_at_boundary(node: Node<'_>, source: &str) -> bool {
    let plain = !source[node.byte_range()].chars().any(|ch| {
        ch.is_whitespace()
            || matches!(
                ch,
                '\'' | '"' | '\\' | '`' | '#' | '(' | ')' | '{' | '}' | ';' | '&' | '|' | '<' | '>'
            )
    });
    plain
        && match source.as_bytes().get(node.end_byte()) {
            Some(b' ' | b'\t' | b'\n') => true,
            Some(b')' | b'|') => node.parent().is_some_and(|node| node.kind() == "case_item"),
            _ => false,
        }
}

fn has_line_continuation(text: &[u8]) -> bool {
    text.windows(2).any(|pair| pair == b"\\\n")
}

/// Bash closes ANSI-C quoting at the first single quote not escaped by an
/// odd run of backslashes, irrespective of how it decodes the resulting word.
fn ansi_c_ends_at_quote(text: &[u8]) -> bool {
    let Some(tail) = text.strip_prefix(b"$'") else {
        return false;
    };
    let mut escaped = false;
    for (at, byte) in tail.iter().enumerate() {
        match byte {
            b'\\' => escaped = !escaped,
            b'\'' if !escaped => return at + 1 == tail.len(),
            _ => escaped = false,
        }
    }
    false
}

/// Without quoting, nested expansions, or grouping punctuation, the first
/// `}` closes a braced parameter. Do not model the shell's operand-specific
/// parsing rules outside that subset.
fn plain_expansion_ends_at_brace(text: &[u8]) -> bool {
    let Some(tail) = text.strip_prefix(b"${") else {
        return false;
    };
    for (at, byte) in tail.iter().enumerate() {
        match byte {
            b'}' => return at + 1 == tail.len(),
            b'(' | b')' | b'{' | b'\\' | b'\'' | b'"' | b'`' | b'$' => return false,
            _ => {}
        }
    }
    false
}

/// Bash closes a backtick substitution at its first unescaped backtick,
/// even inside quotes, and unescapes the body before parsing it. Only accept
/// simple bodies for which neither step can change the grammar's reading.
fn backtick_ends_at_close(text: &[u8]) -> bool {
    let Some(tail) = text.strip_prefix(b"`") else {
        return false;
    };
    tail.iter()
        .position(|byte| matches!(byte, b'`' | b'\\' | b'\'' | b'"' | b'\n'))
        .is_some_and(|at| tail[at] == b'`' && at + 1 == tail.len())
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
    while let Some(current) = ancestor.filter(|_| !super::scan_limit::expired()) {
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
        if super::scan_limit::expired() {
            return None;
        }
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
            && (!heredoc.in_substitution || invisible_to_counting(source, shell))
    })
}

/// Bash 3.2 finds the end of a `$(…)`, `<(…)` or `>(…)` by counting
/// parentheses, and reads a heredoc body inside it as code while counting.
/// The substitution ends where the grammar ends it only when the body holds
/// nothing that counting reacts to: no parenthesis, quote, backtick, `#`,
/// backslash or `$`. The terminator line must also be exactly the delimiter.
fn invisible_to_counting(source: &str, shell: &ShellHeredoc) -> bool {
    !source[shell.body_start..shell.end_line_start]
        .bytes()
        .any(|byte| {
            matches!(
                byte,
                b'(' | b')' | b'\'' | b'"' | b'`' | b'#' | b'\\' | b'$'
            )
        })
        && source[shell.end_line_start..shell.end_line_end] == shell.delimiter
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

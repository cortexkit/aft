//! Heredoc opener lines with literal redirects before a pipe.
//!
//! tree-sitter-bash 0.25 parses redirects after a heredoc delimiter
//! (`cat <<'EOF' 2>&1`) and a pipe right after the delimiter
//! (`cat <<'EOF' | tail`), but not the two together
//! (`cat <<'EOF' 2>&1 | tail`): it reads the pipe and the next command as more
//! redirect targets inside an `ERROR`. Bash runs that line exactly like
//! `cat 2>&1 <<'EOF' | tail`. A heredoc only replaces stdin, the redirects
//! accepted here never read or name stdin, and bash performs redirections in
//! order, so moving them in front of the operator changes nothing.
//!
//! [`repair`] builds that same-length copy, with the redirects moved in front
//! of the heredoc operator, and parses it with [`parse_checked`], so every rule
//! of the checked parse (heredoc boundaries, dropped bytes, line
//! continuations, hidden substitutions) applies to the copy. The copy is used
//! only when all of these hold:
//! - the operator is a plain `<<` or `<<-` after a blank (no descriptor such
//!   as `3<<`), outside any substitution, and the only `<<` on its physical
//!   line, which has no backslash outside the delimiter word and does not
//!   continue the line before it;
//! - between the delimiter word and a `|` or `|&` on the same line there are
//!   only blanks and one or more literal redirects (see
//!   [`literal_output_redirect`]), and a command follows the pipe on that line;
//! - the body is quoted, or unquoted with only literal text and plain
//!   parameter lookups: bash expands an unquoted body when it performs the
//!   redirection, so a body that runs code could see the moved redirects
//!   already applied (a truncated output file, for example);
//! - a witness copy of the line with those redirects blanked out parses
//!   checked, and the moved copy's tree is the witness tree plus exactly those
//!   redirects, as file redirects of the command that owns the heredoc;
//! - the original line, the witness and the moved copy put every heredoc body
//!   and terminator at the same offsets. For the original line, whose parse
//!   failed, those offsets come from this module's model of where bash ends
//!   each body (`pair`).
//!
//! The moved copy keeps every byte range outside the opener line's moved part,
//! and the owning command's statement spans the whole moved part. The
//! permission scanner therefore reads argv words, redirect targets and its
//! readability checks (whether every part of the line is shell syntax it
//! models) from the copy, which bash runs the same way, and builds command
//! patterns from the original line, so rules and approvals match the text the
//! user wrote.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use super::{
    maskable_unquoted_body, pair, parse, parse_checked, plain_source, preorder, tree_heredocs,
    ShellHeredoc, TreeHeredoc,
};

/// One heredoc opener line to rewrite. In the original line the opener
/// (operator and delimiter word) comes first, then blanks, then the redirects.
struct Edit {
    /// The `<<` or `<<-` operator through the end of the delimiter word.
    opener: Range<usize>,
    /// Each literal redirect, in order.
    redirects: Vec<Range<usize>>,
    /// Blanks between the delimiter word and the first redirect.
    gap: Range<usize>,
    /// The pipe operator after the last redirect.
    following: Range<usize>,
}

impl Edit {
    /// From the first redirect through the end of the last one, including
    /// the blanks between them.
    fn redirect_span(&self) -> Range<usize> {
        self.gap.end
            ..self
                .redirects
                .last()
                .map_or(self.gap.end, |range| range.end)
    }

    /// How far the opener moves to the right in the copy.
    fn shift(&self) -> usize {
        self.redirect_span().len() + self.gap.len()
    }

    /// Where the moved redirects sit in the copy.
    fn moved_span(&self) -> Range<usize> {
        self.opener.start..self.opener.start + self.redirect_span().len()
    }
}

/// A checked tree for `source` and the same-length copy it was parsed from,
/// when `source` fails to parse only because of literal redirects between a
/// heredoc opener and a pipe. See the module documentation.
pub(in crate::bash_permissions) fn repair(source: &str) -> Option<(Tree, String)> {
    if !source.contains("<<") || !plain_source(source) {
        return None;
    }
    let original = parse(source)?;
    if !original.root_node().has_error() {
        return None;
    }
    let original_heredocs = tree_heredocs(&original);
    let original_bodies = pair(source, &original_heredocs, false)?;
    let edits: Vec<Edit> = original_bodies
        .iter()
        .filter_map(|(heredoc, body)| plan(source, heredoc, body))
        .collect();
    if edits.is_empty() {
        return None;
    }

    // The error tree can mistake the command after the pipe for a redirect
    // target, so it cannot vouch for the line's structure. The witness, with
    // only the proven literal redirects blanked, shows how the rest of the
    // line parses without any help from the moved text.
    let bytes = source.as_bytes();
    let mut witness = bytes.to_vec();
    let mut copy = bytes.to_vec();
    for edit in &edits {
        let redirects = edit.redirect_span();
        witness[redirects.clone()].fill(b' ');
        let moved = edit.moved_span();
        let gap_end = moved.end + edit.gap.len();
        copy[moved.clone()].copy_from_slice(&bytes[redirects]);
        copy[moved.end..gap_end].copy_from_slice(&bytes[edit.gap.clone()]);
        copy[gap_end..gap_end + edit.opener.len()].copy_from_slice(&bytes[edit.opener.clone()]);
    }
    let witness = String::from_utf8(witness).ok()?;
    let copy = String::from_utf8(copy).ok()?;
    let witness_tree = parse_checked(&witness)?;
    let moved_tree = parse_checked(&copy)?;

    (same_heredocs(source, &original_bodies, &witness, &witness_tree, &[])
        && same_heredocs(source, &original_bodies, &copy, &moved_tree, &edits)
        && same_tree(&witness_tree, &moved_tree, &edits)
        && edits
            .iter()
            .all(|edit| moved_redirects_owned(&witness_tree, &moved_tree, edit)))
    .then_some((moved_tree, copy))
}

fn plan(source: &str, heredoc: &TreeHeredoc, body: &ShellHeredoc) -> Option<Edit> {
    let (word_start, word_end) = heredoc.word;
    let before = source[..word_start].trim_end_matches([' ', '\t']);
    let operator = if before.ends_with("<<-") { "<<-" } else { "<<" };
    let start = before.strip_suffix(operator)?.len();
    // A blank before the operator rules out a descriptor (`3<<`) and `<<<`.
    if !matches!(
        source.as_bytes().get(start.checked_sub(1)?),
        Some(b' ' | b'\t')
    ) || heredoc.in_substitution
        || heredoc.in_backticks
        || (!body.quoted
            && !maskable_unquoted_body(&source.as_bytes()[body.body_start..body.end_line_start]))
    {
        return None;
    }
    let line_start = source[..start].rfind('\n').map_or(0, |offset| offset + 1);
    let newline = word_end + source[word_end..].find('\n')?;
    let line = &source[line_start..newline];
    // One heredoc per line, and no backslash outside the delimiter word: a
    // second opener or a line continuation would change which text belongs
    // to this line.
    if line.match_indices("<<").count() != 1
        || source[..line_start].ends_with("\\\n")
        || source[line_start..word_start].contains('\\')
        || source[word_end..newline].contains('\\')
    {
        return None;
    }
    let rest = source[word_end..newline].as_bytes();
    let gap = blank_len(rest);
    if gap == 0 {
        return None;
    }
    let mut at = gap;
    let mut redirects = Vec::new();
    let following = loop {
        let len = literal_output_redirect(&rest[at..])?;
        let end = at + len;
        redirects.push(word_end + at..word_end + end);
        at = end + blank_len(&rest[end..]);
        if let Some(len) = pipe_operator(&rest[at..]) {
            break word_end + at..word_end + at + len;
        }
        // Redirects must be separated by blanks.
        if at == end {
            return None;
        }
    };
    Some(Edit {
        opener: start..word_end,
        redirects,
        gap: word_end..word_end + gap,
        following,
    })
}

fn blank_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(bytes.len())
}

/// The length of a `|` or `|&` that a command follows on the same line.
fn pipe_operator(rest: &[u8]) -> Option<usize> {
    let len = match rest {
        [b'|', b'|', ..] => return None,
        [b'|', b'&', ..] => 2,
        [b'|', ..] => 1,
        _ => return None,
    };
    let rhs = &rest[len..];
    let rhs = &rhs[blank_len(rhs)..];
    (!rhs.is_empty() && !matches!(rhs[0], b'#' | b'|' | b'&' | b';')).then_some(len)
}

/// The length of a whole literal output redirect at the start of `bytes`:
/// `>`, `>>`, `>|`, `&>` or `&>>` to a plain path, or `>&N`, each optionally
/// after a descriptor from 1 to 9 (not for `&>`). Neither side may name or
/// read stdin, the descriptor the heredoc sets, because then the order of the
/// two redirections would matter. Keeping the whole run in order preserves
/// interactions such as `>out 2>&1`.
fn literal_output_redirect(bytes: &[u8]) -> Option<usize> {
    let digits = bytes
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(bytes.len());
    if digits != 0 && !plain_fd(&bytes[..digits]) {
        return None;
    }
    for op in [b"&>>".as_slice(), b"&>", b">&", b">>", b">|", b">"] {
        let Some(after_op) = bytes[digits..].strip_prefix(op) else {
            continue;
        };
        if digits != 0 && op[0] == b'&' {
            return None;
        }
        let blanks = blank_len(after_op);
        let word = &after_op[blanks..];
        let len = word
            .iter()
            .position(|byte| matches!(byte, b' ' | b'\t' | b'|' | b'&' | b';'))
            .unwrap_or(word.len());
        let target = &word[..len];
        let plain = if op == b">&" {
            plain_fd(target)
        } else {
            plain_path(target)
        };
        return plain.then_some(digits + op.len() + blanks + len);
    }
    None
}

/// One descriptor digit other than stdin's `0`.
fn plain_fd(bytes: &[u8]) -> bool {
    matches!(bytes, [b'1'..=b'9'])
}

/// A plain path target with no quoting or expansion: letters, digits and
/// `_ . - + /` only. It may name a device such as `/dev/null`, but none of the
/// paths bash or the system treat as a socket or as another descriptor.
fn plain_path(bytes: &[u8]) -> bool {
    if bytes.is_empty()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'+' | b'/'))
    {
        return false;
    }
    // Bash opens `/dev/tcp/…` and `/dev/udp/…` as network sockets, and
    // `/dev/stdin`, `/dev/fd/N` and `/proc/self/fd/N` name descriptors,
    // including the heredoc's own stdin.
    !bytes.starts_with(b"/dev/tcp/")
        && !bytes.starts_with(b"/dev/udp/")
        && !bytes
            .split(|&byte| byte == b'/')
            .any(|part| matches!(part, b"fd" | b"stdin" | b"stdout" | b"stderr"))
}

/// Whether `tree`, parsed from `text`, has the same heredocs as the shell
/// model of the original `source`: the same bodies and terminators at the
/// same offsets, with each moved delimiter word shifted by its edit.
fn same_heredocs(
    source: &str,
    before: &[(&TreeHeredoc, ShellHeredoc)],
    text: &str,
    tree: &Tree,
    edits: &[Edit],
) -> bool {
    let heredocs = tree_heredocs(tree);
    let Some(after) = pair(text, &heredocs, false) else {
        return false;
    };
    before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|((old, body), (new, new_body))| {
                let shift = edits
                    .iter()
                    .find(|edit| edit.opener.end == old.word.1)
                    .map_or(0, Edit::shift);
                let body_and_end = body.body_start..body.after(source);
                new.word == (old.word.0 + shift, old.word.1 + shift)
                    && *body == new_body
                    && source.get(body_and_end.clone()) == text.get(body_and_end)
            })
}

/// Whether the moved tree is the witness tree plus the moved redirects: the
/// same nodes in the same order, with the same kinds and ranges once each
/// moved opener is mapped back to its place in the witness.
fn same_tree(witness: &Tree, moved: &Tree, edits: &[Edit]) -> bool {
    let shape = |node: Node<'_>| (node.kind_id(), node.is_named(), node.byte_range());
    let witness_nodes = preorder(witness.root_node()).into_iter().map(shape);
    let moved_nodes = preorder(moved.root_node())
        .into_iter()
        .filter(|node| {
            !edits.iter().any(|edit| {
                let span = edit.moved_span();
                node.start_byte() >= span.start && node.end_byte() <= span.end
            })
        })
        .map(|node| {
            let (kind, named, range) = shape(node);
            (kind, named, unshift(range, edits))
        });
    witness_nodes.eq(moved_nodes)
}

/// A moved-copy range in witness offsets. The copy puts each opener `shift`
/// bytes later and ending where the last redirect ended. Every other offset
/// is the same in both.
fn unshift(range: Range<usize>, edits: &[Edit]) -> Range<usize> {
    let mut start = range.start;
    let mut end = range.end;
    for edit in edits {
        let moved_opener = edit.opener.start + edit.shift();
        let opener_end = edit.redirect_span().end;
        if (moved_opener..opener_end).contains(&start) {
            start -= edit.shift();
        }
        if end > moved_opener && end <= opener_end {
            end -= edit.shift();
        }
    }
    start..end
}

/// The heredoc's statement, when `start` is the start of its operator and a
/// simple command owns it.
fn opener_statement(tree: &Tree, start: usize) -> Option<Node<'_>> {
    let operator = tree
        .root_node()
        .descendant_for_byte_range(start, start + 2)?;
    let opener = operator.parent()?;
    let statement = opener.parent()?;
    (matches!(operator.kind(), "<<" | "<<-")
        && operator.start_byte() == start
        && opener.kind() == "heredoc_redirect"
        && statement.kind() == "redirected_statement"
        && statement
            .child_by_field_name("body")
            .is_some_and(|body| body.kind() == "command"))
    .then_some(statement)
}

/// Whether, in the moved copy, the redirects are file redirects of the same
/// statement that owns the heredoc in the witness, and the pipe follows the
/// heredoc in both. A redirect read as an argument, or attached to another
/// command, would apply to something else.
fn moved_redirects_owned(witness: &Tree, moved: &Tree, edit: &Edit) -> bool {
    let Some(before) = opener_statement(witness, edit.opener.start) else {
        return false;
    };
    let Some(after) = opener_statement(moved, edit.opener.start + edit.shift()) else {
        return false;
    };
    if before.byte_range() != after.byte_range()
        || ![before, after].iter().all(|node| {
            node.descendant_for_byte_range(edit.following.start, edit.following.end)
                .is_some_and(|op| {
                    op.byte_range() == edit.following
                        && matches!(op.kind(), "|" | "|&")
                        && op
                            .parent()
                            .is_some_and(|parent| parent.kind() == "pipeline")
                })
        })
    {
        return false;
    }
    let span = edit.moved_span();
    let mut cursor = after.walk();
    let moved: Vec<_> = after
        .children_by_field_name("redirect", &mut cursor)
        .filter(|node| node.start_byte() >= span.start && node.end_byte() <= span.end)
        .map(|node| (node.kind(), node.byte_range()))
        .collect();
    let offset = edit.gap.end - edit.opener.start;
    let expected: Vec<_> = edit
        .redirects
        .iter()
        .map(|range| ("file_redirect", range.start - offset..range.end - offset))
        .collect();
    moved == expected
}

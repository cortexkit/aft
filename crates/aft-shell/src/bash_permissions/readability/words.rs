use super::Checker;
use crate::bash_parse::decode_literal_word;
use tree_sitter::Node;

pub(super) fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count())
        .take_while(|_| !super::super::scan_limit::expired())
        .filter_map(move |index| node.child(index as u32))
}

pub(super) fn fields<'tree>(node: Node<'tree>, field: &str) -> Vec<Node<'tree>> {
    node.children_by_field_name(field, &mut node.walk())
        .collect()
}

pub(super) fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source[node.byte_range()].trim_start_matches([' ', '\t'])
}

pub(super) fn fixed(node: Node<'_>, source: &str) -> Option<String> {
    decode_literal_word(text(node, source))
}

pub(in crate::bash_permissions) fn locale_quote(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "translated_string" {
        return true;
    }
    // The grammar can leave the `$` outside the string node when another
    // word part touches it. Check the original spelling, not its parent node.
    if node.kind() != "string" {
        return false;
    }
    if source[node.byte_range()].starts_with("$\"") {
        return true;
    }
    let Some((b'$', before)) = source.as_bytes()[..node.start_byte()].split_last() else {
        return false;
    };
    before
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count()
        % 2
        == 0
}

pub(super) fn name(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Builtins can interpret the text inside brackets as Bash arithmetic, even
/// when the entire argument was shell-quoted. Accept only constant indices.
pub(super) fn name_operand(text: &str) -> Option<&str> {
    let variable = match text.split_once('[') {
        Some((variable, index)) if super::integer(index.strip_suffix(']')?) => variable,
        Some(_) => return None,
        None => text,
    };
    name(variable).then_some(variable)
}

pub(super) fn path_head(raw: &str) -> Option<String> {
    let quoted = raw.strip_prefix('"').and_then(|raw| raw.strip_suffix('"'));
    let suffix = raw
        .strip_prefix("~/")
        .or_else(|| quoted.unwrap_or(raw).strip_prefix("$HOME/"))
        .or_else(|| quoted.unwrap_or(raw).strip_prefix("${HOME}/"))?;
    (!suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b)))
    .then(|| format!("/{suffix}"))
}

// Some grammar tokens (notably regexes and heredoc fragments) are opaque.
// Do not accept a token that might hide an expansion which can execute code.
fn no_hidden_expansions(text: &str) -> bool {
    if text.contains("\\\n") {
        // Bash removes continuations before recognizing expansion starters.
        let joined = text.replace("\\\n", "");
        return !joined.contains("\\\n") && no_hidden_expansions(&joined);
    }
    let mut rest = text.as_bytes().iter();
    while let Some(&next) = rest.next() {
        match next {
            b'\\' => {
                rest.next();
            }
            b'`' => return false,
            b'$' if matches!(rest.as_slice().first(), Some(b'(' | b'[' | b'{')) => return false,
            b'<' | b'>' if rest.as_slice().first() == Some(&b'(') => return false,
            _ => {}
        }
    }
    true
}

/// tree-sitter-bash reads `==` and `=~` among a simple command's arguments
/// (`echo a == b`, `test a == a`) as an operator node followed by an operand.
/// Outside `[[ ]]`, `(( ))` and test conditions, which have their own nodes,
/// bash passes either spelling as a plain literal word. The grammar's reading
/// matches bash only when the operator is a whole word with blanks on both
/// sides and its operand is on the same line: across a newline or a comment
/// the grammar would take the next command's first word as the operand.
/// The operand must also be a word bash reads the same way. A `regex` token
/// can run past blanks and `;` up to a closing bracket, so only a plain
/// literal one is accepted. A digit word glued to `<` or `>` is a descriptor
/// for bash, which the grammar reads as an operand instead.
pub(in crate::bash_permissions) fn bare_comparison_word(operator: Node<'_>, source: &str) -> bool {
    if operator.is_named() || !matches!(operator.kind(), "==" | "=~") {
        return false;
    }
    let bytes = source.as_bytes();
    let blanks = |gap: &[u8]| !gap.is_empty() && gap.iter().all(|b| matches!(b, b' ' | b'\t'));
    let (Some(before), Some(operand)) = (
        operator.prev_sibling(),
        operator.next_sibling().filter(Node::is_named),
    ) else {
        return false;
    };
    // The gaps are measured from the neighbouring nodes, so an escaped blank
    // inside the previous word does not count as a separator.
    matches!(&source[operator.byte_range()], "==" | "=~")
        && before.end_byte() < operator.start_byte()
        && blanks(&bytes[before.end_byte()..operator.start_byte()])
        && blanks(&bytes[operator.end_byte()..operand.start_byte()])
        && (operand.kind() != "regex" || plain_literal(&source[operand.byte_range()]))
        && !matches!(bytes.get(operand.end_byte()), Some(b'<' | b'>'))
}

/// Text bash reads as one literal word: no blank, operator, quote, escape,
/// expansion, glob or tilde character.
fn plain_literal(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:,@%+=-".contains(&b))
}

#[derive(Default)]
struct BraceExpansion {
    groups: Vec<bool>,
    dot: bool,
}

impl BraceExpansion {
    fn in_word(&mut self, node: Node<'_>, source: &str) -> bool {
        match node.kind() {
            "command_name" | "concatenation" => {
                children(node).any(|piece| self.in_word(piece, source))
            }
            "word" | "number" => self.unquoted(text(node, source)),
            _ => {
                // Quoted segments and substitutions can be items in a brace
                // group, but their contents are not delimiters of that group.
                self.dot = false;
                false
            }
        }
    }

    fn unquoted(&mut self, raw: &str) -> bool {
        let mut bytes = raw.bytes();
        while let Some(byte) = bytes.next() {
            match byte {
                b'\\' => {
                    if bytes.next() == Some(b'\n') {
                        continue;
                    }
                }
                b'{' => self.groups.push(false),
                b'}' if self.groups.pop() == Some(true) => return true,
                b',' | b'.' if byte == b',' || self.dot => {
                    if let Some(group) = self.groups.last_mut() {
                        *group = true;
                    }
                }
                _ => {}
            }
            self.dot = byte == b'.';
        }
        false
    }
}

fn parameter(raw: &str) -> bool {
    name(raw)
        || !raw.is_empty()
            && (raw.bytes().all(|b| b.is_ascii_digit())
                || matches!(raw, "@" | "*" | "#" | "?" | "-" | "$" | "!"))
}

impl Checker<'_> {
    pub(super) fn word(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        self.check_word(node, local)
            .or_else(|| super::scan_report::cannot_read(node, self.source))
    }

    fn check_word(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if matches!(node.kind(), "command_name" | "word" | "concatenation") {
            let raw = text(node, self.source);
            // Only an unquoted pattern is expanded by the shell as a glob.
            if node.kind() == "word"
                && raw.contains(['*', '?', '['])
                && decode_literal_word(raw).is_none()
            {
                super::scan_report::note_partly_read();
            }
            if raw.contains('{') {
                let joins_next = self.source[node.end_byte()..].starts_with("\\\n");
                let mut braces = BraceExpansion::default();
                // The grammar can split a word at a continuation. Bash joins
                // the pieces, so a group open at that boundary can still expand.
                if (raw.contains('}') || joins_next)
                    && (braces.in_word(node, self.source)
                        || joins_next && !braces.groups.is_empty())
                {
                    return None;
                }
            }
        }
        self.word_parts(node, local)
    }

    fn word_parts(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        if node.is_error() || node.is_missing() {
            return None;
        }
        match node.kind() {
            "word" | "number" | "variable_name" | "regex" | "extglob_pattern"
            | "string_content" => no_hidden_expansions(text(node, self.source)).then_some(()),
            "raw_string" | "ansi_c_string" => Some(()),
            "string" | "concatenation" | "command_name" => {
                for child in children(node) {
                    match child.kind() {
                        "$" => {
                            // The grammar splits a locale string glued to a word
                            // into `$` and a plain string. Bash can translate it.
                            if node.kind() == "concatenation"
                                && child
                                    .next_sibling()
                                    .is_some_and(|next| next.kind() == "string")
                            {
                                return None;
                            }
                        }
                        "\"" => {}
                        _ if child.is_named() => self.word_parts(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "simple_expansion" => {
                let raw = text(node, self.source).strip_prefix('$')?;
                if parameter(raw) {
                    super::scan_report::note_partly_read();
                    Some(())
                } else {
                    None
                }
            }
            "expansion" => self.parameter_expansion(node, local),
            "command_substitution" | "process_substitution" => self.statement(node, local),
            "arithmetic_expansion" => self.arithmetic(node, local),
            _ if bare_comparison_word(node, self.source) => Some(()),
            _ => None,
        }
    }

    fn parameter_expansion(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        let raw = text(node, self.source)
            .strip_prefix("${")?
            .strip_suffix('}')?;
        // The grammar uses the same token for a prefix operator and a bare
        // special parameter in forms such as `${#}` and `${!}`.
        if parameter(raw) {
            return Some(());
        }
        let mut expanded = false;
        for child in children(node) {
            match child.kind() {
                "${" | "}" | ":-" | "-" | ":+" | "+" | "#" | "##" | "%" | "%%" | "/" | "//"
                | "^^" | ",," => {}
                "subscript" if !expanded => {
                    let array = child.child_by_field_name("name")?;
                    let index = child.child_by_field_name("index")?;
                    let index = text(index, self.source);
                    if !name(text(array, self.source))
                        || !(matches!(index, "@" | "*") || super::integer(index))
                    {
                        return None;
                    }
                    expanded = true;
                }
                "variable_name" | "special_variable_name" | "number" if !expanded => {
                    parameter(text(child, self.source)).then_some(())?;
                    expanded = true;
                }
                _ if child.is_named() && expanded => self.word_parts(child, local)?,
                _ => return None,
            }
        }
        expanded.then_some(())
    }

    pub(super) fn redirect(&mut self, node: Node<'_>, local: bool) -> Option<()> {
        match node.kind() {
            "file_redirect" => {
                // The grammar can put a descriptor allocation in the preceding word.
                // Bash evaluates its variable name; do not treat it as an ordinary file redirect.
                if self.source[..node.start_byte()].ends_with('}') {
                    let prefix = self.source[..node.start_byte()].strip_suffix('}')?;
                    if prefix.rsplit_once('{').is_some_and(|(before, _)| {
                        before
                            .bytes()
                            .last()
                            .is_none_or(|b| b" \t\n;|&(<>".contains(&b))
                    }) {
                        return None;
                    }
                }
                for child in children(node) {
                    match child.kind() {
                        "<" | ">" | ">>" | "<>" | ">&" | "<&" | ">&-" | "<&-" | "&>" | "&>>"
                        | ">|" => {}
                        "file_descriptor" => {
                            text(child, self.source)
                                .bytes()
                                .all(|b| b.is_ascii_digit())
                                .then_some(())?;
                        }
                        _ if child.is_named() => self.word(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "herestring_redirect" => {
                for child in children(node) {
                    match child.kind() {
                        "<<<" | "file_descriptor" => {}
                        _ if child.is_named() => self.word(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "heredoc_redirect" => {
                let mut quoted = false;
                let args = fields(node, "argument");
                for child in children(node) {
                    match child.kind() {
                        "<<" | "<<-" | "file_descriptor" | "heredoc_end" | "&&" | "||" => {}
                        "heredoc_start" => {
                            quoted = text(child, self.source).contains(['\'', '"', '\\']);
                        }
                        "heredoc_body" if quoted => {}
                        "heredoc_body" => {
                            let mut end = child.start_byte();
                            for part in children(child).filter(Node::is_named) {
                                no_hidden_expansions(&self.source[end..part.start_byte()])
                                    .then_some(())?;
                                if part.kind() == "heredoc_content" {
                                    no_hidden_expansions(text(part, self.source)).then_some(())?;
                                } else {
                                    self.word(part, local)?;
                                }
                                end = part.end_byte();
                            }
                            no_hidden_expansions(&self.source[end..child.end_byte()])
                                .then_some(())?;
                        }
                        "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {
                            self.redirect(child, local)?
                        }
                        // The owning command checks these as ordinary argv words.
                        _ if args.contains(&child) => {}
                        _ if child.is_named() => self.statement(child, local)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            _ => None,
        }
    }
}

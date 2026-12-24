#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub args: Vec<String>,
    pub heredoc: Option<String>,
    pub appends_to: Option<String>,
}

pub fn parse(command: &str) -> Option<ParsedCommand> {
    #[cfg(any(test, feature = "test-support"))]
    PARSE_CALLS.with(|calls| calls.set(calls.get() + 1));
    let command = command.trim();
    if command.is_empty() {
        return None;
    }

    let (header, heredoc) = split_heredoc(command)?;
    let parsed = tokenize(header, heredoc)?;

    if parsed.args.is_empty() {
        return None;
    }

    Some(parsed)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Only the test-support bridge takes the parse counter; the production
// parser above keeps the counter alive in test builds.
#[cfg(feature = "test-support")]
pub(crate) fn take_parse_calls() -> usize {
    PARSE_CALLS.with(|calls| calls.replace(0))
}

fn split_heredoc(command: &str) -> Option<(&str, Option<String>)> {
    let Some(op_start) = find_heredoc_operator(command)? else {
        return Some((command, None));
    };

    let after_operator = op_start + 2;
    // Tab-stripping heredocs need different body and terminator handling.
    if command[after_operator..].starts_with('-') {
        return None;
    }
    let after_spaces = skip_horizontal_space(command, after_operator);
    let (delimiter, consumed) = tokenize_word(&command[after_spaces..])?;
    let delimiter_end = after_spaces + consumed;
    let quoted = command[after_spaces..delimiter_end].contains(['\'', '"', '\\']);
    if delimiter.is_empty() {
        return None;
    }

    let line_start = match command[delimiter_end..].find('\n') {
        Some(offset) => delimiter_end + offset + 1,
        None => return None,
    };

    if !command[delimiter_end..line_start].trim().is_empty() || delimiter.contains('\n') {
        return None;
    }
    let body = &command[line_start..];
    // A terminator must occupy the whole line, not just a line prefix.
    let mut offset = 0;
    let mut terminator = None;
    for line in body.split_inclusive('\n') {
        if line.strip_suffix('\n').unwrap_or(line) == delimiter {
            terminator = Some(offset);
            break;
        }
        offset += line.len();
    }
    let offset = terminator?;
    let content = &body[..offset];
    let rest_start = line_start + offset + delimiter.len();
    // Quote removal on any part of the delimiter disables body expansion.
    if !quoted && content.contains(['$', '`', '\\']) {
        return None;
    }

    let rest = &command[rest_start..];
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    if !rest.trim().is_empty() {
        return None;
    }

    Some((&command[..op_start], Some(content.to_string())))
}

fn find_heredoc_operator(command: &str) -> Option<Option<usize>> {
    let mut quote = Quote::None;
    let mut chars = command.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        match quote {
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                }
            }
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '`' => return None,
                ch if !word_character_is_literal(ch, quote) => return None,
                '\\' => {
                    chars.next();
                }
                _ => {}
            },
            Quote::None => match ch {
                '\'' => quote = Quote::Single,
                '"' => quote = Quote::Double,
                '`' => return None,
                ch if !word_character_is_literal(ch, quote) => return None,
                '\\' => {
                    chars.next();
                }
                '<' if matches!(chars.peek(), Some((_, '<'))) => return Some(Some(idx)),
                _ => {}
            },
        }
    }

    if quote == Quote::None {
        Some(None)
    } else {
        None
    }
}

fn tokenize(header: &str, heredoc: Option<String>) -> Option<ParsedCommand> {
    let mut args = Vec::new();
    let mut token = String::new();
    let mut quote = Quote::None;
    let mut appends_to = None;
    let mut bare_word = true;
    let mut chars = header.char_indices().peekable();

    while let Some((_, ch)) = chars.next() {
        match quote {
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    token.push(ch);
                }
            }
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '`' => return None,
                ch if !word_character_is_literal(ch, quote) => return None,
                '\\' => match chars.next() {
                    Some((_, escaped)) => push_double_quoted_backslash(&mut token, escaped),
                    None => token.push('\\'),
                },
                _ => token.push(ch),
            },
            Quote::None => match ch {
                c if c.is_whitespace() => {
                    push_token(&mut args, &mut token);
                    bare_word = true;
                }
                '\'' => {
                    bare_word = false;
                    quote = Quote::Single;
                }
                '"' => {
                    bare_word = false;
                    quote = Quote::Double;
                }
                '\\' => match chars.next() {
                    Some((_, '\n')) => {}
                    Some((_, escaped)) => {
                        bare_word = false;
                        token.push(escaped);
                    }
                    None => token.push('\\'),
                },
                '`' => return None,
                ch if !word_character_is_literal(ch, quote) => return None,
                '|' | ';' => return None,
                '&' => return None,
                '#' if token.is_empty() && bare_word => return None,
                '>' if matches!(chars.peek(), Some((_, '>'))) => {
                    // An unquoted numeric word adjoining a redirect selects a
                    // descriptor; it is not an echo argument.
                    if bare_word && !token.is_empty() && token.bytes().all(|ch| ch.is_ascii_digit())
                    {
                        return None;
                    }
                    chars.next();
                    push_token(&mut args, &mut token);
                    if appends_to.is_some() {
                        return None;
                    }
                    appends_to = Some(read_next_redirect_target(header, &mut chars)?);
                    if has_non_space_remainder(&mut chars) {
                        return None;
                    }
                    break;
                }
                '>' | '<' => return None,
                _ => token.push(ch),
            },
        }
    }

    if quote != Quote::None {
        return None;
    }
    push_token(&mut args, &mut token);

    if heredoc.is_some() && appends_to.is_none() {
        return None;
    }

    Some(ParsedCommand {
        args,
        heredoc,
        appends_to,
    })
}

fn push_token(args: &mut Vec<String>, token: &mut String) {
    if !token.is_empty() {
        args.push(std::mem::take(token));
    }
}

fn read_next_redirect_target(
    header: &str,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Option<String> {
    while matches!(chars.peek(), Some((_, c)) if c.is_whitespace()) {
        chars.next();
    }

    let start = chars.peek().map(|(idx, _)| *idx).unwrap_or(header.len());
    let remainder = &header[start..];
    let mut parsed = tokenize_word(remainder)?;
    if parsed.0.is_empty() {
        return None;
    }
    while let Some((idx, _)) = chars.peek() {
        if *idx < start + parsed.1 {
            chars.next();
        } else {
            break;
        }
    }
    Some(std::mem::take(&mut parsed.0))
}

fn tokenize_word(input: &str) -> Option<(String, usize)> {
    tokenize_literal_word(input, false, false, false, false)
}

/// Decode one complete shell word, retaining an explicitly empty argument.
pub(crate) fn decode_literal_word(input: &str) -> Option<String> {
    let (word, consumed) = tokenize_literal_word(input, true, true, false, false)?;
    (!input.is_empty() && consumed == input.len()).then_some(word)
}

/// Read a protected-path candidate from a word with checked shell boundaries.
/// `Ok(None)` means the word visibly expands; `Err(())` means the word could
/// not be decoded, even as the fixed prefix of an expansion.
pub(crate) fn decode_escape_argument_word(input: &str) -> Result<Option<String>, ()> {
    let (word, consumed) = tokenize_literal_word(input, true, true, true, true).ok_or(())?;
    let tail = &input[consumed..];
    if tail.is_empty() {
        Ok(Some(word))
    } else if tail.starts_with(['$', '`', '*', '?', '[', '{', '~'])
        || tail.starts_with("<(")
        || tail.starts_with(">(")
    {
        Ok(None)
    } else {
        Err(())
    }
}

/// Decode the fixed beginning of a parsed word, stopping at shell expansion.
pub(crate) fn decode_literal_prefix(input: &str) -> String {
    tokenize_literal_word(input, true, true, true, false).map_or_else(String::new, |(word, _)| word)
}

/// `word` with each ANSI-C quoted part (`$'…'`) replaced by a single-quoted
/// spelling of the text bash makes of it, so quote removal can read the word
/// as a literal. `$'…'` is quoting, not an expansion: `$'\x2e\x2e'` is the
/// literal `..`. Inside double quotes `$'` is plain text and is kept. `None`
/// when a part uses an escape whose result isn't modelled (`\c`, `\u`, a
/// NUL) or is never closed.
pub(crate) fn requote_ansi_c(word: &str) -> Option<String> {
    let mut out = String::with_capacity(word.len());
    let mut quote = Quote::None;
    let mut chars = word.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        match quote {
            Quote::Single => {
                out.push(ch);
                if ch == '\'' {
                    quote = Quote::None;
                }
            }
            Quote::Double => {
                out.push(ch);
                match ch {
                    '"' => quote = Quote::None,
                    '\\' => out.extend(chars.next().map(|(_, next)| next)),
                    _ => {}
                }
            }
            Quote::None => match ch {
                '$' if chars.next_if(|&(_, next)| next == '\'').is_some() => {
                    let (decoded, _) = ansi_c_quote(&mut chars)?;
                    out.push('\'');
                    out.push_str(&decoded.replace('\'', "'\\''"));
                    out.push('\'');
                }
                '\\' => {
                    out.push(ch);
                    out.extend(chars.next().map(|(_, next)| next));
                }
                '\'' => {
                    out.push(ch);
                    quote = Quote::Single;
                }
                '"' => {
                    out.push(ch);
                    quote = Quote::Double;
                }
                _ => out.push(ch),
            },
        }
    }
    Some(out)
}

fn tokenize_literal_word(
    input: &str,
    top_level: bool,
    ansi_c: bool,
    prefix: bool,
    escape_argument: bool,
) -> Option<(String, usize)> {
    let mut token = String::new();
    let mut quote = Quote::None;
    let mut consumed = 0;
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if top_level && quote == Quote::None {
            if matches!(ch, ' ' | '\t' | '\n' | ';' | '&' | '|' | '>') {
                consumed = idx;
                break;
            }
            if matches!(ch, '(' | ')' | '<') {
                return prefix.then_some((token, idx));
            }
        }
        consumed = idx + ch.len_utf8();
        match quote {
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    token.push(ch);
                }
            }
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '`' => return prefix.then_some((token, idx)),
                ch if !word_character_is_literal(ch, quote) => {
                    return prefix.then_some((token, idx))
                }
                '\\' => match chars.next() {
                    Some((next_idx, escaped)) => {
                        consumed = next_idx + escaped.len_utf8();
                        push_double_quoted_backslash(&mut token, escaped);
                    }
                    None => token.push('\\'),
                },
                _ => token.push(ch),
            },
            Quote::None => match ch {
                ' ' | '\t' | '\n' => {
                    consumed = idx;
                    break;
                }
                '\'' => quote = Quote::Single,
                '"' => quote = Quote::Double,
                '$' if ansi_c && chars.next_if(|&(_, ch)| ch == '\'').is_some() => {
                    let (quoted, end) = ansi_c_quote(&mut chars)?;
                    token.push_str(&quoted);
                    consumed = end;
                }
                '\\' => match chars.next() {
                    Some((next_idx, escaped)) => {
                        consumed = next_idx + escaped.len_utf8();
                        // Bash removes an unquoted backslash-newline before
                        // word recognition, including inside option spellings.
                        if escaped != '\n' {
                            token.push(escaped);
                        }
                    }
                    None => token.push('\\'),
                },
                '|' | ';' | '<' | '>' | '`' => return prefix.then_some((token, idx)),
                '&' if matches!(chars.peek(), Some((_, '&'))) => {
                    return prefix.then_some((token, idx))
                }
                // A quote beside the tilde keeps it as the name it is, also a
                // quote around nothing.
                '~' if escape_argument
                    && token.is_empty()
                    && (input[..idx].ends_with(['"', '\''])
                        || matches!(chars.peek(), Some((_, '"' | '\'')))) =>
                {
                    token.push(ch)
                }
                // Tilde expansion starts a word or an assignment value.
                // Elsewhere, as in a Git revision, it is a literal byte.
                '~' if escape_argument && !token.is_empty() && !token.ends_with(['=', ':']) => {
                    token.push(ch)
                }
                // A plain brace group with no list or range is literal, as
                // in Git's @{upstream} selector.
                '{' if escape_argument
                    && input[idx + 1..].split_once('}').is_some_and(|(body, _)| {
                        body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    }) =>
                {
                    token.push(ch)
                }
                '}' if escape_argument => token.push(ch),
                ch if !word_character_is_literal(ch, quote) => {
                    return prefix.then_some((token, idx))
                }
                _ => token.push(ch),
            },
        }
    }

    if quote == Quote::None {
        Some((token, consumed))
    } else {
        None
    }
}

fn ansi_c_quote(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Option<(String, usize)> {
    let mut bytes = Vec::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\'' => return Some((String::from_utf8(bytes).ok()?, index + 1)),
            '\\' => {
                let (_, escape) = chars.next()?;
                let byte = match escape {
                    'a' => 7,
                    'b' => 8,
                    'e' | 'E' => 27,
                    'f' => 12,
                    'n' => b'\n',
                    'r' => b'\r',
                    't' => b'\t',
                    'v' => 11,
                    '\\' | '\'' | '"' | '?' => escape as u8,
                    'x' => {
                        let (_, first) = chars.next_if(|&(_, ch)| ch.is_ascii_hexdigit())?;
                        let first = first.to_digit(16)?;
                        if let Some((_, second)) = chars.next_if(|&(_, ch)| ch.is_ascii_hexdigit())
                        {
                            (first * 16 + second.to_digit(16)?) as u8
                        } else {
                            first as u8
                        }
                    }
                    '0'..='7' => {
                        let mut value = escape.to_digit(8)?;
                        for _ in 0..2 {
                            let Some((_, digit)) = chars.next_if(|&(_, ch)| ch.is_digit(8)) else {
                                break;
                            };
                            value = value * 8 + digit.to_digit(8)?;
                        }
                        u8::try_from(value).ok()?
                    }
                    _ => return None,
                };
                // Do not guess how a shell version handles a decoded NUL.
                if byte == 0 {
                    return None;
                }
                bytes.push(byte);
            }
            ch => bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    None
}

/// Literal top-level commands for the legacy prefix policy. Unsupported
/// expansions, background execution, stdin and file writes decline routing.
pub fn parse_top_level(line: &str) -> Option<Vec<Vec<String>>> {
    let mut rest = line;
    let mut commands = Vec::new();
    let mut command = Vec::new();
    while !rest.is_empty() {
        rest = rest.trim_start_matches([' ', '\t', '\r']);
        if rest.is_empty() {
            break;
        }
        if rest.starts_with('#') {
            rest = rest.find('\n').map_or("", |i| &rest[i..]);
            continue;
        }
        if !rest.starts_with("&>") {
            if let Some(separator) = ["&&", "||", ";", "\n", "|"]
                .into_iter()
                .find(|s| rest.starts_with(s))
            {
                if command.is_empty() {
                    return None;
                }
                commands.push(std::mem::take(&mut command));
                rest = &rest[separator.len()..];
                continue;
            }
            if rest.starts_with('&') {
                return None;
            }
        }
        let descriptor_end = rest.bytes().take_while(u8::is_ascii_digit).count();
        let redirect = if rest[descriptor_end..].starts_with('>') {
            Some(&rest[descriptor_end..])
        } else {
            rest.strip_prefix('&').filter(|r| r.starts_with('>'))
        };
        if let Some(mut tail) = redirect {
            tail = &tail[1..];
            if let Some(fd) = tail.strip_prefix('&') {
                let n = fd.bytes().take_while(u8::is_ascii_digit).count();
                let n = if n == 0 && fd.starts_with('-') { 1 } else { n };
                if n == 0 {
                    return None;
                }
                rest = &fd[n..];
                continue;
            }
            if tail.starts_with(['>', '|']) {
                tail = &tail[1..];
            }
            tail = tail.trim_start_matches([' ', '\t', '\r']);
            let (target, consumed) = tokenize_literal_word(tail, true, false, false, false)?;
            if target != "/dev/null" {
                return None;
            }
            rest = &tail[consumed..];
            continue;
        }
        let (word, consumed) = tokenize_literal_word(rest, true, false, false, false)?;
        if consumed == 0 {
            return None;
        }
        command.push(word);
        rest = &rest[consumed..];
    }
    if !command.is_empty() {
        commands.push(command);
    }
    Some(commands)
}

fn has_non_space_remainder(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>) -> bool {
    chars.any(|(_, ch)| !ch.is_whitespace())
}

fn skip_horizontal_space(input: &str, start: usize) -> usize {
    input[start..]
        .char_indices()
        .find_map(|(offset, ch)| (!matches!(ch, ' ' | '\t')).then_some(start + offset))
        .unwrap_or(input.len())
}

fn push_double_quoted_backslash(token: &mut String, escaped: char) {
    match escaped {
        '\n' => {}
        '$' | '`' | '"' | '\\' => token.push(escaped),
        _ => {
            token.push('\\');
            token.push(escaped);
        }
    }
}

fn word_character_is_literal(ch: char, quote: Quote) -> bool {
    // Escaped characters are consumed separately. Single quotes disable all
    // expansion; double quotes still allow parameter and command substitution.
    // History expansion (!) is disabled in non-interactive bash.
    match quote {
        Quote::Single => true,
        Quote::Double => !matches!(ch, '$' | '`'),
        Quote::None => !matches!(ch, '$' | '`' | '*' | '?' | '[' | '{' | '}' | '~'),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

#[cfg(test)]
pub(super) mod tests {
    use super::parse;

    use super::LITERAL_APPEND_CASES;

    #[test]
    fn a_tilde_beside_quotes_is_read_as_a_name() {
        for (raw, word) in [
            (r#"""~/key"#, "~/key"),
            ("''~/key", "~/key"),
            (r#"~""/key"#, "~/key"),
            ("~''", "~"),
        ] {
            assert_eq!(
                super::decode_escape_argument_word(raw),
                Ok(Some(word.into())),
                "{raw}"
            );
        }
        for raw in ["~/key", "~", "\\\n~/key", "a=~/key"] {
            assert_eq!(super::decode_escape_argument_word(raw), Ok(None), "{raw:?}");
        }
    }

    #[test]
    fn literal_prefix_retains_shell_quoting_without_resolving_expansions() {
        for (raw, prefix) in [
            (r#"'--pre'="$PROGRAM""#, "--pre="),
            (r#""--pre=$PROGRAM""#, "--pre="),
            (r#"--pre\=$PROGRAM"#, "--pre="),
            (r#""$PROGRAM""#, ""),
        ] {
            assert_eq!(super::decode_literal_prefix(raw), prefix);
            assert_eq!(super::decode_literal_word(raw), None);
        }
    }

    #[test]
    fn append_shell_control_syntax_declines() {
        for command in [
            "echo hi #note >> notes.txt",
            "echo hi 2>> notes.txt",
            "echo hi &>> notes.txt",
            "echo hi & >> notes.txt",
        ] {
            assert!(parse(command).is_none(), "must decline: {command}");
        }
        for command in [
            "echo '#note' >> notes.txt",
            "echo \\#note >> notes.txt",
            "echo x#note >> notes.txt",
            "echo '2'>> notes.txt",
            "echo \\2>> notes.txt",
            "echo '&' >> notes.txt",
            "echo \\& >> notes.txt",
        ] {
            assert!(parse(command).is_some(), "must accept literal: {command}");
        }
    }

    #[test]
    fn append_unquoted_continuation_matches_literal_words() {
        let command = "echo hel\\\nlo >> notes.txt";
        assert_eq!(parse(command).unwrap().args, ["echo", "hello"]);
        assert_eq!(
            super::parse_top_level("echo hel\\\nlo").unwrap(),
            vec![vec!["echo", "hello"]]
        );
    }

    #[test]
    fn literal_append_table() {
        for command in LITERAL_APPEND_CASES {
            assert!(parse(command).is_some(), "must accept: {command}");
        }
        for command in [
            "cat >> notes.txt <<-EOF\n\ttext\n\tEOF",
            "cat >> notes.txt <<-'EOF'\n\t$HOME\n\tEOF",
            "cat >> notes.txt <<EOF ignored\ntext\nEOF",
        ] {
            assert!(parse(command).is_none(), "must decline: {command}");
        }
    }

    #[test]
    fn unquoted_heredoc_expansions_decline() {
        for body in ["$HOME $(date)", "`date`", "back\\slash"] {
            let command = format!("cat >> notes.txt <<EOF\n{body}\nEOF");
            assert!(parse(&command).is_none(), "must decline: {command}");
        }
    }

    #[test]
    fn expanding_words_decline() {
        let mut accepted = Vec::new();
        for word in [
            "$?",
            "$$",
            "$!",
            "$#",
            "$*",
            "$@",
            "$-",
            "$0",
            "$9",
            "$HOME",
            "${HOME}",
            "$(date)",
            "$((1 + 2))",
            "`date`",
            "$'hello'",
            "$\"hello\"",
            "*",
            "?",
            "[abc]",
            "{a,b}",
            "{1..3}",
            "~",
            "~root",
            "\"$?\"",
            "\"$$\"",
            "\"`date`\"",
        ] {
            for command in [
                format!("echo {word} >> notes.txt"),
                format!("echo hi >> {word}"),
            ] {
                if parse(&command).is_some() {
                    accepted.push(command);
                }
            }
        }
        assert!(accepted.is_empty(), "must decline: {accepted:?}");
    }
}

#[cfg(any(test, feature = "test-support"))]
pub const LITERAL_APPEND_CASES: &[&str] = &[
    "echo plain words >> notes.txt",
    "echo '$? $$ $! $# $* $@ $- $0 $9 $HOME ${HOME} $(date) $((1+2)) `date`' >> notes.txt",
    "echo '* ? [abc] {a,b} {1..3} ~ ~root' >> notes.txt",
    "echo \"* ? [abc] {a,b} {1..3} ~ ~root\" >> notes.txt",
    "echo \\$HOME \\`date\\` \\* \\? \\[abc] \\{a,b\\} \\~root >> notes.txt",
    "echo \"\\$HOME \\`date\\`\" >> notes.txt",
    "echo hello! >> notes.txt",
    "echo hi >> 'notes.txt'",
    "echo hi >> \"notes.txt\"",
    "cat >> notes.txt <<EOF\nliteral text\nEOF",
    "cat >> notes.txt <<EOF\nEOF",
    "cat >> notes.txt <<'EOF'\n$HOME $(date) `date` \\literal\nEOF",
    "cat >> notes.txt <<\"EOF\"\n$HOME $(date) `date` \\literal\nEOF",
    "cat >> notes.txt <<\\EOF\n$HOME $(date) `date` \\literal\nEOF",
    "cat >> notes.txt <<E'OF'\n$HOME\nEOF",
    "cat >> notes.txt <<'EOF'\nEOFsuffix\nmore\nEOF",
];

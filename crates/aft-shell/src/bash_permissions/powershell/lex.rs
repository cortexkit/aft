// Ported from OpenCode (packages/core/src/shell/scan.ts, 5b84793fac).
// Copyright (c) 2025 opencode. MIT License; see ../../../THIRD-PARTY-NOTICES.txt.

use std::{collections::HashSet, sync::LazyLock};

use regex::Regex;

use super::{effects, scan_list, spend, Block, Opaque, ScanContext, ScannedCommand};

// JavaScript's source positions, length bound and work budget count UTF-16 code units.
pub(super) struct Source<'a> {
    text: &'a str,
    utf16: Vec<u16>,
    byte_offsets: Vec<Option<usize>>,
}

impl<'a> Source<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut utf16 = Vec::new();
        let mut byte_offsets = Vec::new();
        for (byte, ch) in text.char_indices() {
            byte_offsets.push(Some(byte));
            if ch.len_utf16() == 2 {
                byte_offsets.push(None);
            }
            utf16.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
        }
        byte_offsets.push(Some(text.len()));
        Self {
            text,
            utf16,
            byte_offsets,
        }
    }

    pub fn len(&self) -> usize {
        self.utf16.len()
    }

    pub fn unit(&self, at: usize) -> u16 {
        self.utf16.get(at).copied().unwrap_or_default()
    }

    pub fn at(&self, at: usize) -> char {
        char::from_u32(self.unit(at) as u32).unwrap_or('\u{fffd}')
    }

    pub fn units(&self, start: usize, end: usize) -> &[u16] {
        &self.utf16[start..end]
    }

    pub fn slice(&self, start: usize, end: usize) -> String {
        String::from_utf16_lossy(self.units(start, end))
    }

    pub fn byte_distance(&self, start: usize, end: usize) -> usize {
        // The delimiter and the start of its word are both character boundaries.
        self.byte_offsets[end].unwrap() - self.byte_offsets[start].unwrap()
    }

    pub(super) fn suffix(&self, at: usize) -> &str {
        self.byte_offsets
            .get(at)
            .copied()
            .flatten()
            .map_or("", |byte| &self.text[byte..])
    }

    pub fn trim(&self, mut start: usize, mut end: usize) -> (usize, usize) {
        while start < end && is_space(self.at(start)) {
            start += 1;
        }
        while start < end && is_space(self.at(end - 1)) {
            end -= 1;
        }
        (start, end)
    }

    pub fn starts(&self, at: usize, ascii: &str) -> bool {
        self.suffix(at).starts_with(ascii)
    }

    pub fn starts_ignore_ascii_case(&self, at: usize, ascii: &str) -> bool {
        self.suffix(at)
            .as_bytes()
            .get(..ascii.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(ascii.as_bytes()))
    }

    pub fn find(&self, at: usize, ascii: &str) -> Option<usize> {
        let offset = self.suffix(at).find(ascii)?;
        Some(at + self.suffix(at)[..offset].encode_utf16().count())
    }

    pub fn find_newline(&self, at: usize) -> Option<usize> {
        self.utf16[at..]
            .iter()
            .position(|&unit| unit == 10 || unit == 13)
            .map(|pos| pos + at)
    }
}

// RegExp \s in JavaScript does not use Rust's Unicode White_Space definition.
pub(super) fn is_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub(super) fn keyword_boundary(c: char) -> bool {
    c == '\0' || is_space(c) || "&(),;{|}".contains(c)
}
pub(super) fn stop_boundary(c: char) -> bool {
    c == '\0' || is_space(c) || ";|&(){}".contains(c)
}
pub(super) fn dot_invocation_boundary(c: char) -> bool {
    c == '\0' || is_space(c) || "\"'$(),;{|}&".contains(c)
}

pub(super) fn keyword(input: &Source<'_>, at: usize) -> Option<(String, usize)> {
    let tail = input.suffix(at);
    let len = tail.bytes().take_while(u8::is_ascii_alphabetic).count();
    (len != 0 && keyword_boundary(input.at(at + len)))
        .then(|| (tail[..len].to_ascii_lowercase(), at + len))
}

pub(super) fn follows_paren(input: &Source<'_>, mut at: usize) -> bool {
    while is_space(input.at(at)) {
        at += 1;
    }
    input.at(at) == '('
}

pub(super) fn label(input: &Source<'_>, at: usize) -> Option<usize> {
    let first = input.at(at + 1);
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut end = at + 2;
    while input.at(end).is_ascii_alphanumeric() || input.at(end) == '_' {
        end += 1;
    }
    // The label's greedy word can backtrack to a loop keyword adjacent to it.
    let mut next = end;
    while is_space(input.at(next)) {
        next += 1;
    }
    let heads = ["while", "for", "foreach", "do", "switch"];
    if heads.iter().any(|head| {
        input.starts_ignore_ascii_case(next, head) && keyword_boundary(input.at(next + head.len()))
    }) {
        return Some(end);
    }
    for head in heads {
        if let Some(start) = end.checked_sub(head.len()).filter(|&start| start > at + 1) {
            if input.starts_ignore_ascii_case(start, head) && keyword_boundary(input.at(end)) {
                return Some(start);
            }
        }
    }
    None
}

macro_rules! lazy_regex {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("fixed PowerShell regex"));
    };
}

lazy_regex!(WORD_CHAR, r"[\p{L}\p{Nl}0-9_]");
lazy_regex!(
    PARAMETER_COLON,
    r"\A-[\p{L}\p{Nl}_?][\p{L}\p{Nl}0-9_?-]*:\z"
);
lazy_regex!(TYPE_WORD, r"\A[\p{L}\p{Nl}_][\p{L}\p{Nl}0-9_.#+`\\]*\z");
lazy_regex!(AT_OPENER, r#"\A[({'"\p{L}\p{Nl}0-9_?]"#);
lazy_regex!(
    INDEXABLE_VAR,
    r"\A(?::[\p{L}\p{Nl}0-9_?]|[\p{L}\p{Nl}0-9_])"
);
lazy_regex!(CONVENTIONAL_VAR, r"\A[\p{L}\p{Nl}0-9_]");
lazy_regex!(LETTER, r"\A[\p{L}\p{Nl}]");
lazy_regex!(OPERATOR_LETTER, r"\A[\p{L}\p{Nl}_.0-9]");
lazy_regex!(NEGATION_LETTER, r"\A[\p{L}\p{Nl}0-9_?.=]");
lazy_regex!(
    NUMERIC,
    concat!(
        r"(?i)\A!*[+-]?(?:(?:0x[0-9a-f]+|0b[01]+|(?:[0-9]+\.[0-9]*|\.[0-9]+)(?:e[+-]?[0-9]+)?)(?:[dln]|u[syl]?|[sy])?(?:[kmgtp]b)?",
        r"(?:\z|[\x09-\x0d \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}!#%&()*+,\-/.;<=>\]|{}])|",
        r"[0-9]+(?:e[+-]?[0-9]+)?(?:[dln]|u[syl]?|[sy])?(?:[kmgtp]b)?",
        r"(?:\z|\.\.|[\x09-\x0d \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}!#%&()*+,\-/;<=>\]|{}])|",
        r"[0-9]+(?:e[+-]?[0-9]+(?:[dln]|u[syl]?|[sy])?(?:[kmgtp]b)?|(?:[dln]|u[syl]?|[sy])(?:[kmgtp]b)?|[kmgtp]b)\.)"
    )
);

pub(super) fn word_character(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || c == '_'
        || (!c.is_ascii() && WORD_CHAR.is_match(c.encode_utf8(&mut [0; 4])))
}
pub(super) fn escape_member(value: &[u16]) -> bool {
    String::from_utf16(value).is_ok_and(|value| WORD_CHAR.is_match(&value))
}
pub(super) fn type_word(value: &[u16]) -> bool {
    String::from_utf16(value).is_ok_and(|value| TYPE_WORD.is_match(&value))
}
pub(super) fn parameter_colon(text: &str) -> bool {
    PARAMETER_COLON.is_match(text)
}
pub(super) fn at_opener(input: &Source<'_>, at: usize) -> bool {
    AT_OPENER.is_match(input.suffix(at))
}
pub(super) fn indexable_var(input: &Source<'_>, at: usize) -> bool {
    INDEXABLE_VAR.is_match(input.suffix(at))
}

pub(super) fn expression(input: &Source<'_>, at: usize) -> bool {
    let c = input.at(at);
    if !matches!(c, '!' | '+' | '-' | '$' | ',' | '.' | '0'..='9') {
        return false;
    }
    let mut var = at;
    while input.at(var) == '!' {
        var += 1;
    }
    if input.starts(var, "++") || input.starts(var, "--") {
        var += 2;
    } else if matches!(input.at(var), '+' | '-') {
        var += 1;
    }
    if input.at(var) == '$' {
        let start = input.at(var + 1);
        let follow = input.at(var + 2);
        if start == '{'
            || (matches!(start, '?' | '$' | '^')
                && (follow == '\0' || is_space(follow) || ";|&(){},#>".contains(follow)))
            || (start == ':' && indexable_var(input, var + 1))
            || CONVENTIONAL_VAR.is_match(input.suffix(var + 1))
        {
            return true;
        }
    }
    let rest = input.suffix(at + 1);
    if match c {
        '!' => !OPERATOR_LETTER.is_match(rest),
        '+' => input.at(at + 1) != '=' && !OPERATOR_LETTER.is_match(rest),
        '-' => input.starts(at, "--") && input.at(at + 2) != '=' || !NEGATION_LETTER.is_match(rest),
        ',' => rest.chars().any(|c| !is_space(c)),
        _ => false,
    } {
        return true;
    }
    if c == '-' {
        for op in ["not", "bnot", "join", "split", "isplit", "csplit"] {
            // ECMAScript's Unicode ignore-case also folds a long s to ASCII s.
            let mut end = at + 1;
            let matches = op.chars().all(|expected| {
                let c = input.at(end);
                end += 1;
                c.eq_ignore_ascii_case(&expected) || (c == 'ſ' && expected == 's')
            });
            if matches && !LETTER.is_match(input.suffix(end)) {
                return true;
            }
        }
    }
    NUMERIC.is_match(input.suffix(at))
}

pub(super) struct Escape {
    pub value: Vec<u16>,
    pub end: usize,
}

pub(super) fn escape(
    input: &Source<'_>,
    start: usize,
    line_continuation: bool,
    skipped: &HashSet<usize>,
) -> Result<Escape, Opaque> {
    let mut at = start + 1;
    while skipped.contains(&at) {
        at += 1;
    }
    if at >= input.len() {
        return Err(Opaque::UnterminatedEscape);
    }
    let c = input.at(at);
    if line_continuation && c == '\r' && input.at(at + 1) == '\n' {
        return Ok(Escape {
            value: vec![13, 10],
            end: at + 2,
        });
    }
    if c == 'u' && input.at(at + 1) == '{' {
        let digits = at + 2;
        let mut end = digits;
        let mut code = 0;
        while let Some(digit) = input.at(end).to_digit(16) {
            code = code * 16 + digit;
            end += 1;
            if end - digits > 6 {
                return Err(Opaque::UnterminatedEscape);
            }
        }
        if end == digits || input.at(end) != '}' || code > 0x10ffff {
            return Err(Opaque::UnterminatedEscape);
        }
        let value = if code <= 0xffff {
            vec![code as u16]
        } else {
            char::from_u32(code)
                .expect("non-BMP scalar")
                .encode_utf16(&mut [0; 2])
                .to_vec()
        };
        return Ok(Escape {
            value,
            end: end + 1,
        });
    }
    let value = match c {
        '0' => 0,
        'a' => 7,
        'b' => 8,
        'e' => 27,
        'f' => 12,
        'n' => 10,
        'r' => 13,
        't' => 9,
        'v' => 11,
        _ => input.unit(at),
    };
    Ok(Escape {
        value: vec![value],
        end: at + 1,
    })
}

pub(super) fn braced_variable(
    input: &Source<'_>,
    start: usize,
    skipped: &HashSet<usize>,
) -> Result<usize, Opaque> {
    let mut at = start + 2;
    while at < input.len() {
        if !skipped.contains(&at) {
            match input.at(at) {
                '`' => {
                    at = escape(input, at, false, skipped)
                        .map_err(|_| Opaque::InvalidStructure)?
                        .end;
                    continue;
                }
                '}' if at > start + 2 => return Ok(at + 1),
                '}' => break,
                _ => {}
            }
        }
        at += 1;
    }
    Err(Opaque::InvalidStructure)
}

pub(super) fn sub_expression(
    input: &Source<'_>,
    start: usize,
    here_string: bool,
    budget: &mut usize,
    skipped: &HashSet<usize>,
) -> Result<(HashSet<usize>, Option<usize>), Opaque> {
    let mut skipped = skipped.clone();
    let mut depth = 1_i32;
    let mut raw_end = None;
    let mut at = start;
    while at < input.len() {
        spend(budget)?;
        let index = at;
        at += 1;
        if skipped.contains(&index) {
            continue;
        }
        match input.at(index) {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && raw_end.is_none() {
                    raw_end = Some(index);
                }
            }
            '"' | '`' if !here_string => {
                let mut next = index + 1;
                while skipped.contains(&next) {
                    next += 1;
                }
                if input.at(next) == '"' {
                    skipped.insert(index);
                    at = next + 1;
                }
            }
            _ => {}
        }
    }
    Ok((skipped, raw_end))
}

pub(super) fn stop_parsing(input: &Source<'_>, start: usize, skipped: &HashSet<usize>) -> usize {
    let mut quoted = false;
    for at in start..input.len() {
        if skipped.contains(&at) {
            continue;
        }
        match input.at(at) {
            '"' => quoted = !quoted,
            '\r' | '\n' => return at,
            '|' if !quoted => return at,
            '&' if !quoted && input.at(at + 1) == '&' => return at,
            _ => {}
        }
    }
    input.len()
}

pub(super) fn here_string(
    input: &Source<'_>,
    start: usize,
    depth: usize,
    context: &mut ScanContext,
    skipped: &HashSet<usize>,
) -> Result<(Vec<u16>, Vec<ScannedCommand>, usize), Opaque> {
    let quote = input.at(start + 1);
    let mut body = start + 2;
    while is_space(input.at(body)) && !matches!(input.at(body), '\r' | '\n') {
        body += 1;
    }
    body += match (input.at(body), input.at(body + 1)) {
        ('\r', '\n') => 2,
        ('\r' | '\n', _) => 1,
        _ => return Err(Opaque::UnterminatedQuote),
    };
    let mut commands = Vec::new();
    let mut line_start = true;
    let mut at = body;
    while at < input.len() {
        spend(&mut context.budget)?;
        let index = at;
        at += 1;
        if skipped.contains(&index) {
            continue;
        }
        let c = input.at(index);
        let next = input.at(at);
        if line_start && c == quote && next == '@' {
            let end = if index > body && input.at(index - 1) == '\n' && input.at(index - 2) == '\r'
            {
                index - 2
            } else if index > body {
                index - 1
            } else {
                index
            };
            return Ok((input.units(body, end).to_vec(), commands, index + 2));
        }
        if quote == '"' {
            if c == '`' {
                at = escape(input, index, false, skipped)?.end;
                line_start = false;
                continue;
            }
            if c == '$' {
                context.unreadable_effects |= effects::unreadable_access(input.suffix(at));
            }
            if c == '$' && next == '{' {
                at = braced_variable(input, index, skipped)?;
                line_start = false;
                continue;
            }
            if c == '$' && next == '(' {
                let (skipped, raw_end) =
                    sub_expression(input, index + 2, true, &mut context.budget, skipped)?;
                let mut result = scan_list(
                    input,
                    index + 2,
                    depth + 1,
                    context,
                    Some(')'),
                    Block::List,
                    &skipped,
                )?;
                commands.append(&mut result.commands);
                at = raw_end.unwrap_or(0).max(result.end) + 1;
                line_start = false;
                continue;
            }
        }
        line_start = matches!(c, '\r' | '\n');
    }
    Err(Opaque::UnterminatedQuote)
}

pub(super) fn redirect(input: &Source<'_>, start: usize) -> Result<Option<(usize, bool)>, Opaque> {
    let mut end = start;
    if input.at(end) == '*' {
        end += 1;
    } else {
        while input.at(end).is_ascii_digit() {
            end += 1;
        }
    }
    if input.at(end) != '>' {
        return Ok(None);
    }
    end += 1;
    if input.at(end) == '>' {
        end += 1;
    }
    let merging = input.at(end) == '&';
    if merging {
        end += 1;
        while input.at(end).is_ascii_digit() {
            end += 1;
        }
    }
    let valid = if merging {
        matches!(
            input.slice(start, end).as_str(),
            "2>&1" | "3>&1" | "4>&1" | "5>&1" | "6>&1" | "*>&1"
        )
    } else {
        matches!(input.at(start), '1'..='6' | '*') && input.at(start + 1) == '>'
            || input.at(start) == '>'
    };
    if !valid {
        return Err(Opaque::InvalidRedirect);
    }
    Ok(Some((end, merging)))
}

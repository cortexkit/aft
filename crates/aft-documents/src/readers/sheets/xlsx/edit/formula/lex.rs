use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Word,
    Number,
    Text,
    Quoted,
    Brackets,
    Error,
    Mark,
}

#[derive(Clone, Copy)]
pub(super) struct Token<'a> {
    pub kind: Kind,
    pub text: &'a str,
    pub at: usize,
    pub spaced: bool,
}

impl Token<'_> {
    pub fn range(self) -> Range<usize> {
        self.at..self.at + self.text.len()
    }
}

pub(super) fn tokens(source: &str) -> Result<Vec<Token<'_>>, &'static str> {
    let mut result = Vec::new();
    let mut rest = source;
    while !rest.is_empty() {
        let trimmed = rest.trim_start_matches(' ');
        let spaced = trimmed.len() != rest.len();
        rest = trimmed;
        let Some(ch) = rest.chars().next() else { break };
        let (kind, len) = match ch {
            '"' | '\'' => {
                let len = quoted(rest, ch)?;
                let kind = if ch == '"' { Kind::Text } else { Kind::Quoted };
                (kind, len)
            }
            '[' => (Kind::Brackets, brackets(rest)?),
            '#' => (Kind::Error, error(rest)?),
            '0'..='9' => (Kind::Number, numeric(rest)?),
            '.' if rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => {
                (Kind::Number, numeric(rest)?)
            }
            '$' => (Kind::Word, rest.find(|ch| !word(ch)).unwrap_or(rest.len())),
            ch if word(ch) => (Kind::Word, rest.find(|ch| !word(ch)).unwrap_or(rest.len())),
            '<' | '>' => (
                Kind::Mark,
                1 + usize::from(
                    rest.starts_with("<=") || rest.starts_with(">=") || rest.starts_with("<>"),
                ),
            ),
            '(' | ')' | '{' | '}' | '+' | '-' | '*' | '/' | '^' | '&' | '=' | '%' | ',' | ':'
            | ';' | '!' => (Kind::Mark, 1),
            _ => return Err("a character doesn't belong here"),
        };
        result.push(Token {
            kind,
            text: &rest[..len],
            at: source.len() - rest.len(),
            spaced,
        });
        rest = &rest[len..];
    }
    Ok(result)
}

fn quoted(text: &str, quote: char) -> Result<usize, &'static str> {
    let mut at = 1;
    let mut doubled = 0;
    while let Some(end) = text[at..].find(quote).map(|pos| pos + at) {
        if text[end + 1..].starts_with(quote) {
            doubled += 1;
            at = end + 2;
        } else {
            if quote == '"' && text[1..end].encode_utf16().count() - doubled > 255 {
                return Err("text between quotes is too long");
            }
            if quote == '\'' && end == 1 {
                return Err("a sheet name is empty");
            }
            return Ok(end + 1);
        }
    }
    Err("a quote is missing")
}

fn brackets(text: &str) -> Result<usize, &'static str> {
    let mut depth = 0usize;
    let mut chars = text.char_indices();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(at + 1);
                }
            }
            '\'' => {
                if !matches!(chars.next(), Some((_, '\'' | '[' | ']' | '#' | '@'))) {
                    return Err("a table column name isn't written correctly");
                }
            }
            _ => {}
        }
    }
    Err("a closing bracket is missing")
}

fn error(text: &str) -> Result<usize, &'static str> {
    // Error constants, unlike a spill marker, start an expression in the file.
    [
        "#GETTING_DATA",
        "#DIV/0!",
        "#VALUE!",
        "#NAME?",
        "#NULL!",
        "#NUM!",
        "#REF!",
        "#N/A",
    ]
    .into_iter()
    .find(|error| {
        text.get(..error.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(error))
    })
    .map(str::len)
    .ok_or("this error or spill marker isn't valid here")
}

fn numeric(text: &str) -> Result<usize, &'static str> {
    let bytes = text.as_bytes();
    let digits = |at: usize| {
        bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let mut at = digits(0);
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let count = digits(at);
        if count == 0 {
            return Err("a decimal point needs digits after it");
        }
        at += count;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let count = digits(at);
        if count == 0 {
            return Err("an exponent needs digits");
        }
        at += count;
    }
    if text[..at]
        .parse::<f64>()
        .ok()
        .is_none_or(|value| !value.is_finite())
    {
        return Err("a number is out of range");
    }
    Ok(at)
}

fn word(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(ch, '_' | '$' | '.' | '\\' | '?')
        || !ch.is_ascii() && !ch.is_whitespace()
}

pub(super) fn name(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|ch| {
        ch.is_alphabetic() || matches!(ch, '_' | '\\') || !ch.is_ascii() && !ch.is_whitespace()
    }) && chars.all(|ch| ch != '$' && word(ch))
}

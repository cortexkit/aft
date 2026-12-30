use super::text::Text;
use super::{Found, RefKind};

pub(super) fn scan<'a>(mut text: Text<'a>, out: &mut Found) -> Text<'a> {
    let budget = text.budget();
    let mut importing = false;
    let mut previous = None;
    while let Some(byte) = text.peek(0) {
        if byte == b'/' && text.peek(1) == Some(b'*') {
            text.next();
            text.next();
            while let Some(byte) = text.next() {
                if byte == b'*' && text.peek(0) == Some(b'/') {
                    text.next();
                    break;
                }
            }
            previous = Some(b'/');
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            let value = string(&mut text);
            if importing {
                out.push(decoded(value, true), RefKind::Stylesheet, false, budget);
                importing = false;
            }
            previous = Some(byte);
            continue;
        }
        if byte == b'@' {
            text.next();
            if name_is(name(&mut text), b"import") {
                importing = true;
            }
            previous = Some(b'@');
            continue;
        }
        let after_name = previous
            .is_some_and(|byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if !after_name && starts_name(text, byte) {
            let name = name(&mut text);
            if text.peek(0) == Some(b'(') && name_is(name, b"url") {
                text.next();
                let kind = if importing {
                    RefKind::Stylesheet
                } else {
                    RefKind::Plain
                };
                url(&mut text, out, kind);
                importing = false;
                previous = Some(b')');
            } else {
                previous = Some(byte);
            }
            continue;
        }
        if matches!(byte, b';' | b'{' | b'}') {
            importing = false;
        }
        text.next();
        if byte == b'\\' {
            previous = text.next();
        } else {
            previous = Some(byte);
        }
    }
    text
}

fn starts_name(text: Text<'_>, byte: u8) -> bool {
    byte.is_ascii_alphabetic()
        || matches!(byte, b'-' | b'_')
        || byte >= 0x80
        || (byte == b'\\' && text.peek(1).is_some_and(|next| next != b'\n'))
}

fn name<'a>(text: &mut Text<'a>) -> Text<'a> {
    let start = *text;
    while let Some(byte) = text.peek(0) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || byte >= 0x80 {
            text.next();
        } else if byte == b'\\' && text.peek(1).is_some_and(|next| next != b'\n') {
            text.next();
            let _ = escape(text, false);
        } else {
            break;
        }
    }
    start.through(*text)
}

fn name_is(name: Text<'_>, wanted: &[u8]) -> bool {
    decoded(name, false)
        .map(|byte| byte.to_ascii_lowercase())
        .eq(wanted.iter().copied())
}

fn string<'a>(text: &mut Text<'a>) -> Text<'a> {
    let quote = text.next().expect("peeked quote");
    let start = *text;
    while let Some(byte) = text.peek(0) {
        if byte == quote || byte == b'\n' {
            break;
        }
        text.next();
        if byte == b'\\' {
            let _ = escape(text, true);
        }
    }
    let value = start.through(*text);
    if text.peek(0) == Some(quote) {
        text.next();
    }
    value
}

fn url(text: &mut Text<'_>, out: &mut Found, kind: RefKind) {
    let budget = text.budget();
    text.consume_while(|byte| byte.is_ascii_whitespace());
    if matches!(text.peek(0), Some(b'\'' | b'"')) {
        let value = decoded(string(text), true);
        text.consume_while(|byte| byte != b')');
        text.next();
        if value.clone().next().is_some() {
            out.push(value, kind, false, budget);
        }
        return;
    }
    let start = *text;
    while let Some(byte) = text.peek(0) {
        match byte {
            b')' => {
                let value = decoded(start.through(*text), false);
                text.next();
                out.push(value, kind, true, budget);
                break;
            }
            b'\'' | b'"' | b'(' => {
                // A malformed argument cannot name a file.
                text.consume_while(|byte| byte != b')');
                text.next();
                break;
            }
            b'\\' => {
                text.next();
                let _ = escape(text, false);
            }
            _ => {
                text.next();
            }
        }
    }
}

type Escaped = std::iter::Take<std::array::IntoIter<u8, 4>>;

fn decoded(mut text: Text<'_>, in_string: bool) -> impl Iterator<Item = u8> + Clone + '_ {
    let mut pending = [0; 4].into_iter().take(0);
    std::iter::from_fn(move || loop {
        if let Some(byte) = pending.next() {
            return Some(byte);
        }
        let byte = text.next()?;
        if byte != b'\\' {
            return Some(byte);
        }
        pending = escape(&mut text, in_string);
    })
}

/// A CSS escape is up to six hex digits plus optional whitespace, or one
/// literal byte. In a string a backslash-newline is a line continuation.
fn escape(text: &mut Text<'_>, in_string: bool) -> Escaped {
    let mut bytes = [0; 4];
    let len = match text.next() {
        None => 0,
        Some(b'\n') if in_string => 0,
        Some(byte) if byte.is_ascii_hexdigit() => {
            let digit = |byte: u8| (byte as char).to_digit(16).unwrap();
            let mut code = digit(byte);
            for _ in 1..6 {
                let Some(next) = text.peek(0).filter(u8::is_ascii_hexdigit) else {
                    break;
                };
                text.next();
                code = code * 16 + digit(next);
            }
            if text.peek(0).is_some_and(|byte| byte.is_ascii_whitespace()) {
                text.next();
            }
            char::from_u32(code)
                .filter(|&ch| ch != '\0')
                .unwrap_or('\u{FFFD}')
                .encode_utf8(&mut bytes)
                .len()
        }
        Some(byte) => {
            bytes[0] = byte;
            1
        }
    };
    bytes.into_iter().take(len)
}

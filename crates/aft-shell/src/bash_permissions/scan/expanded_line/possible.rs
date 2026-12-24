//! The paths that a word with a wildcard or braces may stand for when a part
//! of it isn't known, such as `$X` in `~/.ss*/k*$X`. Anything may stand in
//! place of that part.

use std::path::Path;

use super::braces;
use super::values::Known;
use super::words::{self, Budget, Ch, Found, Reading, Setting, ANY};
use crate::bash_parse::decode_literal_word;

/// Every name on disk that `raw` may match, with the values in `known`. Text
/// before an unknown part also names the folder it lies in, since the part
/// may hold folders itself. A word that begins with the unknown part could
/// lead anywhere; the card shows it as written.
pub(super) fn paths(raw: &str, cwd: Option<&Path>, known: &Known) -> Vec<String> {
    let home = std::env::var("HOME").ok();
    let home = known.get("HOME").or(home.as_ref());
    let setting = Setting {
        cwd,
        home: home.map(|home| home.trim_end_matches('/')),
        pwd: cwd.and_then(Path::to_str),
        braces: true,
        reading: Reading::Possible,
    };
    let mut budget = Budget::new();
    let mut found = Found::default();
    let braced = braces::any(raw);
    for raw in braces::possible(raw) {
        let word = unquote(&raw, &setting, known);
        let unknown = word.iter().any(|ch| ch.is(ANY));
        let wild = word.iter().any(|ch| ch.wild() && ch.c != ANY);
        if !wild && !unknown {
            found.words.push(words::text(&word));
            continue;
        }
        if !wild && !braced {
            continue;
        }
        let start = word.iter().position(|ch| ch.wild()).unwrap_or_default();
        let fixed = words::text(&word[..start]);
        let listed = words::matches(&word, &setting, &mut budget, &mut found).is_some();
        if !listed || (unknown && !fixed.is_empty()) {
            found.words.push(match fixed.rfind('/') {
                Some(slash) => fixed[..=slash].to_owned(),
                None => ".".to_owned(),
            });
        }
    }
    found.words.sort_unstable();
    found.words.dedup();
    found.words
}

/// The characters of `raw` without its quotes, with [`ANY`] in place of each
/// part that isn't known. What follows a part whose end isn't known belongs
/// to it.
fn unquote(raw: &str, setting: &Setting<'_>, known: &Known) -> Vec<Ch> {
    let mut out = Vec::new();
    let mut rest = raw.trim_start_matches("\\\n");
    if let (Some(after), Some(home)) = (rest.strip_prefix('~'), setting.home) {
        if after.is_empty() || after.starts_with('/') {
            out.extend(words::quoted(home));
            rest = after;
        }
    }
    let any = Ch {
        c: ANY,
        quoted: false,
    };
    while !rest.is_empty() {
        let Some((piece, after)) = braces::length(rest).map(|length| rest.split_at(length)) else {
            out.push(any);
            break;
        };
        rest = after;
        match piece.as_bytes()[0] {
            b'\'' => out.extend(words::quoted(&piece[1..piece.len() - 1])),
            b'"' => {
                let mut inner = &piece[1..piece.len() - 1];
                while let Some(first) = inner.chars().next() {
                    let mut length = first.len_utf8();
                    if first == '$' {
                        length = braces::length(inner).unwrap_or(inner.len());
                        let special = special(&inner[..length], &inner[length..]);
                        length += special;
                        match value(&inner[..length], setting, known) {
                            Some(value) => out.extend(words::quoted(&value)),
                            None => out.push(any),
                        }
                    } else if first == '\\' {
                        let next = inner[1..].chars().next().unwrap_or('\\');
                        length += next.len_utf8();
                        if !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                            out.extend(words::quoted("\\"));
                        }
                        if next != '\n' {
                            out.extend(words::quoted(&inner[1..length]));
                        }
                    } else {
                        out.extend(words::quoted(&inner[..length]));
                    }
                    inner = &inner[length.min(inner.len())..];
                }
            }
            b'\\' if piece == "\\\n" => {}
            b'\\' => out.extend(words::quoted(&piece[1..])),
            // `$'…'` is a quote with escapes of its own, `$"…"` a plain one.
            b'$' if piece == "$" && rest.starts_with('\'') => {
                let end = escaped_end(rest);
                match decode_literal_word(&format!("${}", &rest[..end])) {
                    Some(text) => out.extend(words::quoted(&text)),
                    None => out.push(any),
                }
                rest = &rest[end..];
            }
            b'$' if piece == "$" && rest.starts_with('"') => {}
            b'$' => {
                let special = special(piece, rest);
                let name = &raw[raw.len() - rest.len() - piece.len()..][..piece.len() + special];
                rest = &rest[special..];
                match value(name, setting, known) {
                    // The shell splits a value at blanks.
                    Some(value) if !value.contains(char::is_whitespace) => {
                        out.extend(value.chars().map(|c| Ch { c, quoted: false }));
                    }
                    _ => out.push(any),
                }
            }
            b'(' | b')' | b'<' | b'>' | b'|' | b'&' | b';' => {
                out.push(any);
                break;
            }
            _ => out.extend(piece.chars().map(|c| Ch { c, quoted: false })),
        }
    }
    out
}

/// The length of the sign after a lone `$` that makes it a variable: `$@`.
fn special(piece: &str, rest: &str) -> usize {
    usize::from(piece == "$" && rest.starts_with(['@', '*', '#', '?', '$', '!', '-']))
}

/// The text that `name`, a variable or a lone `$`, stands for.
fn value(name: &str, setting: &Setting<'_>, known: &Known) -> Option<String> {
    let bare = name[1..].trim_start_matches('{').trim_end_matches('}');
    if name == "$" {
        return Some("$".to_owned());
    }
    known.get(bare).cloned().or_else(|| {
        match bare {
            "HOME" => setting.home,
            "PWD" => setting.pwd,
            _ => None,
        }
        .map(str::to_owned)
    })
}

/// The length of the `$'…'` part of which `rest` starts at the first quote.
fn escaped_end(rest: &str) -> usize {
    let mut escaped = false;
    for (at, c) in rest.char_indices().skip(1) {
        match c {
            '\'' if !escaped => return at + 1,
            '\\' => escaped = !escaped,
            _ => escaped = false,
        }
    }
    rest.len()
}

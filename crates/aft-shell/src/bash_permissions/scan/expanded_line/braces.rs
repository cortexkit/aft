//! Brace expansion of a word as written. The shell does it first, and only
//! then reads variables, `~` and quotes: `$HOME{a,b}` is `$HOMEa $HOMEb`.

use super::words::{Budget, MAX_WORDS};

/// Braces in one word. Reading them goes one call deeper for each.
const MAX_BRACES: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Open,
    Close,
    Comma,
    Text,
}

/// A piece of a word that brace expansion doesn't divide.
#[derive(Clone, Copy)]
struct Part<'a> {
    text: &'a str,
    kind: Kind,
}

/// The words, as written, that the shell makes of the braces in `raw`. `None`
/// when that isn't certain.
pub(super) fn spread(raw: &str, budget: &mut Budget) -> Option<Vec<String>> {
    if !raw.contains('{') {
        return Some(vec![raw.to_owned()]);
    }
    let parts = parts(raw)?;
    if parts.iter().filter(|part| part.kind == Kind::Open).count() > MAX_BRACES {
        budget.too_deep = true;
        return None;
    }
    expand(&parts, false)
}

/// Whether `raw` holds a brace that isn't quoted.
pub(super) fn any(raw: &str) -> bool {
    raw.contains('{')
        && parts_until(raw)
            .0
            .iter()
            .any(|part| part.kind == Kind::Open)
}

/// A word, as written, for a part that isn't known.
const UNKNOWN: &str = "$?";

/// [`spread`], with [`UNKNOWN`] or a wildcard for what isn't certain.
pub(super) fn possible(raw: &str) -> Vec<String> {
    let (mut parts, whole) = parts_until(raw);
    if !whole {
        parts.push(Part {
            text: UNKNOWN,
            kind: Kind::Text,
        });
    }
    if parts.iter().filter(|part| part.kind == Kind::Open).count() > MAX_BRACES {
        return vec![up_to_brace(&parts)];
    }
    expand(&parts, true).unwrap_or_else(|| vec![up_to_brace(&parts)])
}

fn up_to_brace(parts: &[Part<'_>]) -> String {
    let before = parts.iter().take_while(|part| part.kind != Kind::Open);
    before.map(|part| part.text).chain([UNKNOWN]).collect()
}

fn parts(raw: &str) -> Option<Vec<Part<'_>>> {
    let (parts, whole) = parts_until(raw);
    whole.then_some(parts)
}

/// The parts of `raw` up to one that can't be read, and whether none is.
fn parts_until(raw: &str) -> (Vec<Part<'_>>, bool) {
    let mut parts = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let Some(length) = length(rest) else {
            return (parts, false);
        };
        let kind = match rest.as_bytes()[0] {
            b'{' => Kind::Open,
            b'}' => Kind::Close,
            b',' => Kind::Comma,
            _ => Kind::Text,
        };
        let (text, after) = rest.split_at(length);
        parts.push(Part { text, kind });
        rest = after;
    }
    (parts, true)
}

/// The length of the first piece of `rest`. `None` for one that never ends,
/// and for a command inside the word.
pub(super) fn length(rest: &str) -> Option<usize> {
    let first = rest.chars().next()?;
    match first {
        '\'' => Some(rest[1..].find('\'')? + 2),
        '"' => quoted(rest),
        '\\' => Some(1 + rest[1..].chars().next()?.len_utf8()),
        '$' => variable(rest),
        '`' => None,
        _ => Some(first.len_utf8()),
    }
}

fn quoted(rest: &str) -> Option<usize> {
    let mut at = 1;
    loop {
        let next = rest[at..].chars().next()?;
        at += match next {
            '"' => return Some(at + 1),
            '\\' => 1 + rest[at + 1..].chars().next()?.len_utf8(),
            '`' => return None,
            '$' => variable(&rest[at..])?,
            _ => next.len_utf8(),
        };
    }
}

/// The length of `$name` or `${name}`, or of a `$` that names nothing.
fn variable(rest: &str) -> Option<usize> {
    let name = |text: &str| {
        text.bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count()
    };
    match rest.as_bytes().get(1) {
        Some(b'{') => {
            let end = 2 + name(&rest[2..]);
            (rest.as_bytes().get(end) == Some(&b'}')).then_some(end + 1)
        }
        Some(b'(') => None,
        _ => Some(1 + name(&rest[1..])),
    }
}

/// Lists (`{a,b}`) and simple ranges (`{1..3}`). With `lenient`, a part that
/// can't be read may be anything.
fn expand(parts: &[Part<'_>], lenient: bool) -> Option<Vec<String>> {
    let join = |parts: &[Part<'_>]| parts.iter().map(|part| part.text).collect::<String>();
    let Some(open) = parts.iter().position(|part| part.kind == Kind::Open) else {
        return Some(vec![join(parts)]);
    };
    let mut depth = 0;
    let mut commas = vec![open];
    let mut close = None;
    for (index, part) in parts.iter().enumerate().skip(open) {
        match part.kind {
            Kind::Open => depth += 1,
            Kind::Close => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            Kind::Comma if depth == 1 => commas.push(index),
            _ => {}
        }
    }
    let Some(close) = close else {
        return lenient.then(|| vec![up_to_brace(parts)]);
    };
    let inner = join(&parts[open + 1..close]);
    let middles = if commas.len() > 1 {
        commas.push(close);
        let mut middles = Vec::new();
        for pair in commas.windows(2) {
            middles.extend(expand(&parts[pair[0] + 1..pair[1]], lenient)?);
            if middles.len() > MAX_WORDS {
                return None;
            }
        }
        middles
    } else if inner.is_empty() {
        // `{}` is itself.
        vec!["{}".to_owned()]
    } else if let Some(words) = range(&inner) {
        words
    } else if !lenient {
        return None;
    } else if inner.contains("..") {
        vec!["*".to_owned()]
    } else {
        expand(&parts[open + 1..close], lenient)?
            .iter()
            .map(|word| format!("{{{word}}}"))
            .collect()
    };
    let tails = expand(&parts[close + 1..], lenient)?;
    if middles.len().checked_mul(tails.len())? > MAX_WORDS {
        return None;
    }
    let head = join(&parts[..open]);
    let mut out = Vec::new();
    for middle in &middles {
        for tail in &tails {
            let made = format!("{head}{middle}{tail}");
            // The shell drops a word that ends up empty.
            if made.is_empty() {
                if lenient {
                    continue;
                }
                return None;
            }
            out.push(made);
        }
    }
    Some(out)
}

fn range(inner: &str) -> Option<Vec<String>> {
    let (from, to) = inner.split_once("..")?;
    let number = |text: &str| {
        // A leading zero pads every number.
        let digits = text.strip_prefix('-').unwrap_or(text);
        (digits.len() <= 6
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && (digits == "0" || !digits.starts_with('0')))
        .then(|| text.parse::<i64>().ok())?
    };
    let mut words: Vec<String> = if let (Some(from), Some(to)) = (number(from), number(to)) {
        if from.abs_diff(to) >= MAX_WORDS as u64 {
            return None;
        }
        (from.min(to)..=from.max(to))
            .map(|number| number.to_string())
            .collect()
    } else {
        let (&[from], &[to]) = (from.as_bytes(), to.as_bytes()) else {
            return None;
        };
        let same_case = (from.is_ascii_lowercase() && to.is_ascii_lowercase())
            || (from.is_ascii_uppercase() && to.is_ascii_uppercase());
        if !same_case {
            return None;
        }
        (from.min(to)..=from.max(to))
            .map(|byte| char::from(byte).to_string())
            .collect()
    };
    let falls = match (number(from), number(to)) {
        (Some(from), Some(to)) => from > to,
        _ => from > to,
    };
    if falls {
        words.reverse();
    }
    Some(words)
}

/// `raw` with its braces spread, for a word in a loop over `variable`.
/// `None` also when a part of a brace would give `$variable` another name.
pub(super) fn spread_beside(raw: &str, variable: &str, budget: &mut Budget) -> Option<String> {
    let words = spread(raw, budget)?;
    let longer = |word: &String| {
        parts(word).is_none_or(|parts| {
            parts.iter().any(|part| {
                part.text
                    .strip_prefix('$')
                    .and_then(|name| name.strip_prefix(variable))
                    .is_some_and(|more| !more.is_empty())
            })
        })
    };
    (!words.iter().any(longer)).then(|| words.join(" "))
}

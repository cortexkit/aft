//! Directory operands modeled only for runon's checkout-write preflight.

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

// The runner chooses this path, so treating the caller's TMPDIR as its value
// would do local filesystem lookups against the wrong directory.
const RUNNER_TEMP: &str = "\0runner-temp";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Bindings(Rc<BTreeMap<String, String>>);

impl Bindings {
    pub(super) fn new() -> Self {
        Self(Rc::new(BTreeMap::from([(
            "TMPDIR".into(),
            RUNNER_TEMP.into(),
        )])))
    }

    pub(super) fn join(mut self, other: Self) -> Self {
        if self != other {
            Rc::make_mut(&mut self.0).retain(|key, value| other.0.get(key) == Some(value));
        }
        self
    }

    pub(super) fn word(&self, raw: &str) -> Option<String> {
        let unquoted = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(raw);
        if unquoted == "$(mktemp -d)" {
            return Some(RUNNER_TEMP.into());
        }
        expand_word(raw, |name| self.0.get(name).map(String::as_str))
    }

    pub(super) fn operand(&self, raw: &str, track_oldpwd: bool) -> Option<String> {
        let word = self.word(raw)?;
        if word == "-" && track_oldpwd {
            return self.0.get("OLDPWD").cloned();
        }
        Some(word)
    }

    pub(super) fn assign(&mut self, raw: &str) {
        if let Some((name, value)) = raw.split_once('=') {
            let value = self.word(value);
            self.set(name, value);
        }
    }

    pub(super) fn forget(&mut self, name: &str) {
        self.set(name, None);
    }

    pub(super) fn forget_all(&mut self) {
        Rc::make_mut(&mut self.0).clear();
    }

    pub(super) fn remember_previous(&mut self, cwd: Option<&Path>) {
        self.set("OLDPWD", cwd.and_then(Path::to_str).map(str::to_owned));
    }

    fn set(&mut self, name: &str, value: Option<String>) {
        let map = Rc::make_mut(&mut self.0);
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            map.insert(name.into(), value);
        } else {
            map.remove(name);
        }
    }
}

pub(super) fn is_runner_temp(word: &str) -> bool {
    word.strip_prefix(RUNNER_TEMP)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
}

pub(in crate::bash_permissions) fn variable_name(name: &str) -> bool {
    let mut chars = name.bytes();
    chars
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(in crate::bash_permissions) fn expand_word<'a>(
    mut raw: &str,
    mut lookup: impl FnMut(&str) -> Option<&'a str>,
) -> Option<String> {
    if raw.starts_with('~') {
        return None;
    }
    let mut text = String::new();
    let mut quote = None;
    while let Some(ch) = raw.chars().next() {
        raw = &raw[ch.len_utf8()..];
        match (quote, ch) {
            (None, '\'' | '"') => quote = Some(ch),
            (Some(open), close) if open == close => quote = None,
            (None | Some('"'), '$') => {
                let (name, rest) = if let Some(braced) = raw.strip_prefix('{') {
                    braced.split_once('}')?
                } else {
                    let end = raw
                        .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                        .unwrap_or(raw.len());
                    raw.split_at(end)
                };
                if !variable_name(name) {
                    return None;
                }
                let value = lookup(name)?;
                if quote.is_none() && value.contains([' ', '\t', '\n', '*', '?', '[']) {
                    return None;
                }
                text.push_str(value);
                raw = rest;
            }
            // Backslashes may be escapes or Windows separators. Neither spelling is guessed.
            (_, '$' | '`' | '*' | '?' | '[' | '{' | '\\' | '\0') => return None,
            _ => text.push(ch),
        }
    }
    quote.is_none().then_some(text)
}

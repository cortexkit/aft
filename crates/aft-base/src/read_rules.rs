//! OpenCode read rules as sent by a personal tool caller.

use regex_automata::meta::Regex;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

const MAX_RULES: usize = 1024;
const MAX_BYTES: usize = 256 * 1024;
const CACHE_SIZE: usize = 8;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    resource: String,
    effect: Effect,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    version: u64,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unknown {
    version: u64,
    unknown: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Wire {
    Known(Rules),
    Unknown(Unknown),
}

#[derive(Debug)]
pub enum RuleList {
    Unknown,
    Known(Arc<Compiled>),
}

#[derive(Debug)]
pub struct InvalidRules;

type Cache = VecDeque<(blake3::Hash, Arc<Compiled>)>;
static CACHE: Mutex<Cache> = Mutex::new(VecDeque::new());

impl RuleList {
    pub fn parse(value: &RawValue) -> Result<Self, InvalidRules> {
        let encoded = value.get();
        if encoded.len() > MAX_BYTES {
            return Err(InvalidRules);
        }
        let key = blake3::hash(encoded.as_bytes());
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = cache.iter().position(|(hash, _)| *hash == key) {
            let entry = cache.remove(at).expect("cache position exists");
            let compiled = Arc::clone(&entry.1);
            cache.push_front(entry);
            return Ok(Self::Known(compiled));
        }
        let rules = match serde_json::from_str::<Wire>(encoded).map_err(|_| InvalidRules)? {
            Wire::Known(rules) if rules.version == 1 && rules.rules.len() <= MAX_RULES => rules,
            Wire::Unknown(Unknown {
                version: 1,
                unknown: true,
            }) => return Ok(Self::Unknown),
            _ => return Err(InvalidRules),
        };
        let compiled = Arc::new(Compiled::new(rules.rules, cfg!(windows))?);
        if cache.len() == CACHE_SIZE {
            cache.pop_back();
        }
        cache.push_front((key, Arc::clone(&compiled)));
        Ok(Self::Known(compiled))
    }
}

/// A single search returns the first matching pattern. Reverse the rules so
/// that the last rule in OpenCode's list takes precedence.
#[derive(Debug)]
pub struct Compiled {
    regex: Option<Regex>,
    effects: Vec<Effect>,
    windows: bool,
    fingerprint: blake3::Hash,
}

impl Compiled {
    fn new(rules: Vec<Rule>, windows: bool) -> Result<Self, InvalidRules> {
        let mut hash = blake3::Hasher::new();
        for rule in &rules {
            hash.update(&(rule.resource.len() as u64).to_le_bytes());
            hash.update(rule.resource.as_bytes());
            hash.update(&[rule.effect as u8]);
        }
        let fingerprint = hash.finalize();
        if rules.is_empty() {
            return Ok(Self {
                regex: None,
                effects: Vec::new(),
                windows,
                fingerprint,
            });
        }
        let patterns = rules
            .iter()
            .rev()
            .map(|rule| pattern(&rule.resource, windows))
            .collect::<Vec<_>>();
        let regex = Regex::builder()
            .configure(Regex::config().nfa_size_limit(Some(32 * 1024 * 1024)))
            .build_many(&patterns)
            .map_err(|_| InvalidRules)?;
        Ok(Self {
            regex: Some(regex),
            effects: rules.into_iter().rev().map(|rule| rule.effect).collect(),
            windows,
            fingerprint,
        })
    }

    pub fn fingerprint(&self) -> blake3::Hash {
        self.fingerprint
    }

    pub fn effect(&self, input: &str) -> Effect {
        self.matched_effect(input).unwrap_or(Effect::Allow)
    }

    pub(crate) fn matched_effect(&self, input: &str) -> Option<Effect> {
        self.regex
            .as_ref()
            .and_then(|regex| {
                let input = normalize_resource(input, self.windows);
                regex.find(input.as_bytes())
            })
            .map(|found| self.effects[found.pattern().as_usize()])
    }
}

fn pattern(resource: &str, windows: bool) -> String {
    let resource = normalize_resource(resource, windows);
    let (main, optional) = resource
        .strip_suffix(" *")
        .map_or((resource.as_ref(), false), |head| (head, true));
    let mut pattern = String::from(r"(?s:\A");
    let mut star = false;
    for ch in main.chars() {
        match ch {
            '*' if !star => pattern.push_str(".*"),
            '*' => {}
            '?' => pattern.push('.'),
            _ => {
                if matches!(
                    ch,
                    '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
                ) {
                    pattern.push('\\');
                }
                pattern.push(ch);
            }
        }
        star = ch == '*';
    }
    if optional {
        pattern.push_str("(?: .*)?");
    }
    pattern.push_str(r"\z)");
    pattern
}

fn normalize_resource(text: &str, windows: bool) -> Cow<'_, str> {
    if windows && text.starts_with(['\\', '/']) {
        let native = text.replace('/', "\\");
        if let Some(plain) = crate::windows_path::non_verbatim_path_text(&native) {
            return Cow::Owned(normalize(&plain, true).into_owned());
        }
    }
    normalize(text, windows)
}

fn normalize(text: &str, windows: bool) -> Cow<'_, str> {
    if !text.as_bytes().iter().any(|byte| {
        *byte == b'\\'
            || *byte >= 0xf0
            || windows && (byte.is_ascii_lowercase() || !byte.is_ascii())
    }) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.encode_utf16()
            .map(|unit| {
                match unit {
                    0x5c => '/',
                    // OpenCode's JavaScript regex has no Unicode flag: `?` matches one UTF-16
                    // code unit. Encode surrogates as scalars outside the BMP so the
                    // Rust regex can also match each one separately.
                    0xd800..=0xdfff => char::from_u32(u32::from(unit) + 0x2800).unwrap(),
                    _ => {
                        let ch = char::from_u32(u32::from(unit)).unwrap();
                        if !windows {
                            return ch;
                        }
                        // JavaScript's non-Unicode ignoreCase uses a single uppercase
                        // character, but doesn't fold non-ASCII characters into ASCII.
                        let mut upper = ch.to_uppercase();
                        let first = upper.next().unwrap();
                        if upper.next().is_none()
                            && first.len_utf16() == 1
                            && (ch.is_ascii() || !first.is_ascii())
                        {
                            first
                        } else {
                            ch
                        }
                    }
                }
            })
            .collect(),
    )
}

/// A comparison spelling only. Open the file using the original path.
pub(crate) fn comparison_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    return Cow::Owned(crate::windows_path::normalize_windows_path(path));
    #[cfg(not(windows))]
    Cow::Borrowed(path)
}

pub(crate) fn relative_to<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    root.parent()?;
    strip_permission_prefix(path, root)
}

fn strip_permission_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    if let Ok(tail) = path.strip_prefix(root) {
        return Some(tail);
    }
    #[cfg(windows)]
    {
        let mut tail = path.components();
        for expected in root.components() {
            let actual = tail.next()?.as_os_str().to_str()?;
            let expected = expected.as_os_str().to_str()?;
            if normalize(actual, true) != normalize(expected, true) {
                return None;
            }
        }
        return Some(tail.as_path());
    }
    #[cfg(not(windows))]
    None
}

/// A fallback resource for a resolved target whose supplied spelling was not
/// retained. There is no relative spelling across drives or UNC shares.
pub fn cwd_relative_permission_path(root: &Path, path: &Path) -> Option<String> {
    let root = comparison_path(root);
    let path = comparison_path(path);
    for (depth, ancestor) in root.ancestors().enumerate() {
        if !ancestor.is_absolute() {
            break;
        }
        if let Some(tail) = strip_permission_prefix(&path, ancestor) {
            let mut relative = std::path::PathBuf::new();
            for _ in 0..depth {
                relative.push("..");
            }
            relative.push(tail);
            return Some(resource_text(&relative).into_owned());
        }
    }
    None
}

/// The path in a host permission question and in local read-rule matching.
pub fn permission_path(root: &Path, canonical_root: &Path, path: &Path) -> String {
    let path = comparison_path(path);
    let root = comparison_path(root);
    let canonical_root = comparison_path(canonical_root);
    resource(&path, &root, &canonical_root).into_owned()
}

pub(crate) fn resource<'a>(path: &'a Path, root: &Path, canonical_root: &Path) -> Cow<'a, str> {
    if let Some(tail) = relative_to(path, root).or_else(|| relative_to(path, canonical_root)) {
        return if tail.as_os_str().is_empty() {
            Cow::Borrowed(".")
        } else {
            resource_text(tail)
        };
    }
    resource_text(path)
}

fn resource_text(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if text.contains('\\') {
        return Cow::Owned(text.replace('\\', "/"));
    }
    text
}

/// Whether host patterns are equivalent after normalizing Windows spelling.
/// Short Windows path aliases and symlink spellings still differ.
pub fn same_permission_path(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        normalize_resource(left, true) == normalize_resource(right, true)
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Case {
        pattern: String,
        path: String,
        platform: String,
        matches: bool,
    }

    #[test]
    fn read_rules_match_the_host_wildcard_vectors() {
        let cases: Vec<Case> = serde_json::from_str(include_str!(
            "../../../test-vectors/read-rule-wildcards.json"
        ))
        .unwrap();
        for case in cases {
            let rules = Compiled::new(
                vec![Rule {
                    resource: case.pattern.clone(),
                    effect: Effect::Deny,
                }],
                case.platform == "win32",
            )
            .unwrap();
            assert_eq!(
                rules.effect(&case.path) == Effect::Deny,
                case.matches,
                "{} {:?} {:?}",
                case.platform,
                case.pattern,
                case.path
            );
        }
    }

    #[test]
    fn read_rules_last_match_wins_in_both_orders() {
        let compile = |orders: [(Effect, &str); 2]| {
            Compiled::new(
                orders
                    .into_iter()
                    .map(|(effect, resource)| Rule {
                        resource: resource.into(),
                        effect,
                    })
                    .collect(),
                false,
            )
            .unwrap()
        };
        for (orders, expected) in [
            (
                [
                    (Effect::Deny, "vault/*"),
                    (Effect::Allow, "vault/example.txt"),
                ],
                Effect::Allow,
            ),
            (
                [
                    (Effect::Allow, "vault/example.txt"),
                    (Effect::Deny, "vault/*"),
                ],
                Effect::Deny,
            ),
        ] {
            let rules = compile(orders);
            assert_eq!(rules.effect("vault/example.txt"), expected);
            assert_eq!(rules.effect("vault/nested/secret.txt"), Effect::Deny);
            assert_eq!(rules.effect("outside.txt"), Effect::Allow);
        }
    }

    #[cfg(windows)]
    #[test]
    fn read_rules_use_the_same_resource_for_verbatim_and_short_project_roots() {
        use crate::read_deny::RuleFilter;

        let written = Path::new(r"D:\AFT-CI~1\project");
        let canonical = Path::new(r"\\?\D:\aft-ci-temporary\project");
        let indexed = Path::new(r"\\?\d:\AFT-CI-TEMPORARY\PROJECT\Sources\Closed.rs");
        let list = Compiled::new(
            vec![Rule {
                resource: "sources/closed.rs".into(),
                effect: Effect::Deny,
            }],
            true,
        )
        .unwrap();
        let filter = RuleFilter::new(Arc::new(list), written, canonical, false);
        assert_eq!(
            permission_path(written, canonical, indexed),
            "Sources/Closed.rs"
        );
        assert_eq!(filter.effect(indexed), Effect::Deny);
        assert_eq!(
            filter.effect(&written.join("sources/closed.rs")),
            Effect::Deny
        );
        assert_eq!(
            filter.effect(&written.join("sources/open.rs")),
            Effect::Allow
        );
    }
}

//! Parameter names read from the text of a function's declaration.

use crate::parser::LangId;

/// The parameters a declaration names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterList {
    /// The name of the object a method is called on, which its call syntax
    /// usually leaves out of the arguments: `self` in Rust and Python, the
    /// declared receiver in Go, a declared `this` in TypeScript.
    pub receiver: Option<String>,
    /// Every other parameter, in order.
    pub names: Vec<String>,
}

/// Extract parameter names from a function signature string.
///
/// Leaves out receivers (`self` in Rust and Python, the receiver of a Go
/// method, TypeScript's `this`), type annotations and default values. Empty when the signature
/// holds no complete parameter list.
pub fn extract_parameters(signature: &str, lang: LangId) -> Vec<String> {
    parameter_list(signature, lang)
        .map(|list| list.names)
        .unwrap_or_default()
}

/// The parameter list of the declaration `declaration` starts with, or `None`
/// when it has none or the text ends inside it. Text after the list is
/// ignored, so the source from the declaration onwards works too.
pub fn parameter_list(declaration: &str, lang: LangId) -> Option<ParameterList> {
    let (mut receiver, start) = parameters_start(declaration, lang)?;
    let mut names = Vec::new();
    for part in split_params(declaration, start, lang)? {
        let part = without_leading_comments(part, lang);
        if part.is_empty() || (lang == LangId::Python && part == "/") {
            continue;
        }
        if let Some(name) = receiver_parameter(part, lang) {
            receiver = Some(name.to_string());
            continue;
        }
        let name = extract_param_name(part, lang);
        if !name.is_empty() {
            names.push(name);
        }
    }
    Some(ParameterList { receiver, names })
}

/// Whether the parameter list of a function whose declaration starts with
/// `first_lines` ends below them: they stop inside the list or inside the
/// generic parameters before it, or, in C and C++, at the return type. False
/// for a function without a list, such as `const run = x => {`, where the next
/// parenthesis belongs to something else.
pub fn parameters_continue_below(first_lines: &str, lang: LangId) -> bool {
    if let Some((_, start)) = parameters_start(first_lines, lang) {
        return split_params(first_lines, start, lang).is_none();
    }
    matches!(lang, LangId::C | LangId::Cpp)
        || Code::new(first_lines, 0, lang)
            .filter(|(_, ch)| *ch == generics_bracket(lang))
            .any(|(at, _)| balanced_end(first_lines, at + 1, lang).is_none())
}

fn generics_bracket(lang: LangId) -> char {
    match lang {
        LangId::Go | LangId::Python => '[',
        _ => '<',
    }
}

/// Whether the bracket at `at` belongs to the name of an operator and opens no
/// generic list: `operator<(const T& other)` in C++, `func < (a: T, b: T)` in
/// Swift, `def <=>(other)` in Ruby.
fn names_operator(text: &str, at: usize) -> bool {
    let sign = |ch: char| matches!(ch, '<' | '=' | '>');
    let named = text[..at]
        .trim_end_matches(|ch: char| sign(ch) || ch.is_whitespace())
        .ends_with("operator");
    named
        || text[at..]
            .trim_start_matches(sign)
            .trim_start()
            .starts_with('(')
}

/// The receiver declared before a Go method's name, and the position just
/// after the `(` that opens the parameter list. `None` when the text ends
/// before it, also when that is inside the generic parameters: a `(` in those
/// belongs to a type.
///
/// The first `(` of a declaration can belong to something else: a visibility
/// (`pub(crate)`), a Go receiver, a generic bound (`F: Fn(u32)`) or a
/// decorator's arguments.
fn parameters_start(text: &str, lang: LangId) -> Option<(Option<String>, usize)> {
    let generics = generics_bracket(lang);
    let mut receiver = None;
    let mut from = match lang {
        LangId::Rust => after_keyword(text, "fn", lang)?,
        LangId::Python => after_keyword(text, "def", lang)?,
        LangId::Go => {
            let after = after_keyword(text, "func", lang)?;
            match go_receiver(text, after, lang) {
                Some((name, end)) => {
                    receiver = Some(name);
                    end
                }
                None => after,
            }
        }
        _ => 0,
    };
    loop {
        let (at, ch) = Code::new(text, from, lang).find(|(_, ch)| *ch == '(' || *ch == generics)?;
        if ch == '(' {
            return Some((receiver, at + 1));
        }
        from = match balanced_end(text, at + 1, lang) {
            Some(end) => end,
            None if names_operator(text, at) => at + 1,
            None => return None,
        };
    }
}

/// The receiver between `func` (which ends at `from`) and a Go method's name,
/// and the position after it. `func (Store) Put()` names only its type.
fn go_receiver(text: &str, from: usize, lang: LangId) -> Option<(String, usize)> {
    let open = from + text[from..].find('(')?;
    if !text[from..open].trim().is_empty() {
        return None;
    }
    let end = balanced_end(text, open + 1, lang)?;
    // A function literal has its parameters here, and no name after them.
    let after = text[end..].trim_start();
    let name = &after[..after.find(|ch| !is_word(ch)).unwrap_or(after.len())];
    if matches!(name, "" | "func") || !after[name.len()..].starts_with('(') {
        return None;
    }
    let declared = text[open + 1..end - 1].trim();
    let name = declared
        .split_once(char::is_whitespace)
        .map_or("_", |(name, _)| name);
    Some((name.to_string(), end))
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// The position after the first `keyword` that is code and a whole word.
fn after_keyword(text: &str, keyword: &str, lang: LangId) -> Option<usize> {
    let mut previous = ' ';
    for (at, ch) in Code::new(text, 0, lang) {
        let end = at + keyword.len();
        if !is_word(previous)
            && text[at..].starts_with(keyword)
            && !text[end..].starts_with(is_word)
        {
            return Some(end);
        }
        previous = ch;
    }
    None
}

/// The position after the bracket that closes the one opened just before
/// `from`.
fn balanced_end(text: &str, from: usize, lang: LangId) -> Option<usize> {
    let mut depth = 1usize;
    for (at, ch) in Code::new(text, from, lang) {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            '>' if text[..at].ends_with(['-', '=']) => {}
            ')' | ']' | '}' | '>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The parameters from `from`, just after the opening `(`, to its matching
/// `)`. `None` when the text ends before it.
fn split_params(text: &str, from: usize, lang: LangId) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = from;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut angles = 0usize;
    for (i, ch) in Code::new(text, from, lang) {
        match ch {
            '(' => parens += 1,
            ')' if parens == 0 => {
                parts.push(&text[start..i]);
                return Some(parts);
            }
            ')' => parens -= 1,
            '[' | '{' => brackets += 1,
            ']' | '}' => brackets = brackets.saturating_sub(1),
            '<' if !matches!(lang, LangId::Python | LangId::JavaScript) => angles += 1,
            '>' if !text[..i].ends_with(['-', '=']) => angles = angles.saturating_sub(1),
            ',' if parens == 0 && brackets == 0 && angles == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// The characters of a declaration outside its string literals and comments,
/// with their positions.
struct Code<'a> {
    text: &'a str,
    at: usize,
    lang: LangId,
}

impl<'a> Code<'a> {
    fn new(text: &'a str, at: usize, lang: LangId) -> Self {
        Self { text, at, lang }
    }
}

impl Iterator for Code<'_> {
    type Item = (usize, char);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let rest = &self.text[self.at..];
            if let Some(length) = comment_length(rest, self.lang) {
                self.at += length;
                continue;
            }
            let ch = rest.chars().next()?;
            let after = &rest[ch.len_utf8()..];
            let quote = match ch {
                '"' | '`' => true,
                '\'' => self.lang != LangId::Rust || rust_char_literal_follows(after),
                _ => false,
            };
            if quote {
                self.at += ch.len_utf8() + quoted_length(after, ch);
                continue;
            }
            let at = self.at;
            self.at += ch.len_utf8();
            return Some((at, ch));
        }
    }
}

/// The length of the rest of a literal through its closing `delimiter`.
fn quoted_length(text: &str, delimiter: char) -> usize {
    let mut escaped = false;
    for (at, ch) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == delimiter {
            return at + ch.len_utf8();
        }
    }
    text.len()
}

fn rust_char_literal_follows(after_quote: &str) -> bool {
    // Rust lifetimes also start with an apostrophe but have no closing one.
    after_quote.starts_with('\\') || after_quote.chars().nth(1) == Some('\'')
}

/// The length of the comment `text` starts with. In Python `//` divides.
fn comment_length(text: &str, lang: LangId) -> Option<usize> {
    let line = |text: &str| text.find('\n').unwrap_or(text.len());
    if lang == LangId::Python {
        return text.starts_with('#').then(|| line(text));
    }
    if text.starts_with("//") {
        return Some(line(text));
    }
    text.strip_prefix("/*")
        .map(|body| body.find("*/").map_or(text.len(), |end| end + 4))
}

fn without_leading_comments(mut part: &str, lang: LangId) -> &str {
    loop {
        part = part.trim();
        match comment_length(part, lang) {
            Some(length) => part = &part[length..],
            None => return part,
        }
    }
}

/// The name of the receiver `part` declares, when it is one: `self`,
/// `&mut self`, `&'a self`, `self: Box<Self>` and the like, or the `this: Type`
/// a TypeScript function can declare first. TypeScript only checks that
/// parameter's type and then erases it, so no argument lands on it.
fn receiver_parameter(part: &str, lang: LangId) -> Option<&'static str> {
    let mut name = part;
    let mut receiver = "self";
    match lang {
        LangId::Python => {}
        LangId::TypeScript | LangId::Tsx | LangId::Vue => receiver = "this",
        LangId::Rust => {
            if let Some(borrowed) = name.strip_prefix('&') {
                name = borrowed.trim_start();
                if name.starts_with('\'') {
                    name = name
                        .split_once(char::is_whitespace)
                        .map_or("", |(_, rest)| rest.trim_start());
                }
            }
            name = name.strip_prefix("mut ").unwrap_or(name).trim_start();
        }
        _ => return None,
    }
    name.strip_prefix(receiver)
        .is_some_and(|rest| rest.is_empty() || rest.trim_start().starts_with(':'))
        .then_some(receiver)
}

/// Extract the parameter name from a single parameter declaration.
///
/// Handles:
/// - TS/JS: `name: Type`, `name = default`, `...name`, `name?: Type`
/// - Python: `name: Type`, `name=default`, `*args`, `**kwargs`
/// - Rust: `name: Type`, `mut name: Type`
/// - Go: `name Type`, `name, name2 Type`
fn extract_param_name(param: &str, lang: LangId) -> String {
    let trimmed = param.trim();

    // Handle rest/spread params
    let working = if let Some(rest) = trimmed.strip_prefix("...") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("**") {
        rest
    } else if trimmed.starts_with('*') && lang == LangId::Python {
        &trimmed[1..]
    } else {
        trimmed
    };

    // Rust: `mut name: Type` → strip `mut `
    let working = if lang == LangId::Rust {
        working.strip_prefix("mut ").unwrap_or(working)
    } else {
        working
    };

    // Strip type annotation (`: Type`) and default values (`= default`)
    // Take only the name part — everything before `:`, `=`, or `?`
    let name = working.split([':', '=']).next().unwrap_or("").trim();

    // Strip trailing `?` (optional params in TS)
    let name = name.trim_end_matches('?');

    // For Go, the name might be just `name Type` — take the first word
    if lang == LangId::Go {
        return name.split_whitespace().next().unwrap_or("").to_string();
    }

    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(signature: &str, lang: LangId) -> Vec<String> {
        extract_parameters(signature, lang)
    }

    #[test]
    fn parameters_come_from_the_list_after_the_function_name() {
        for (signature, lang, expected) in [
            (
                "pub(crate) fn put(key: u32, ttl: u32)",
                LangId::Rust,
                "key,ttl",
            ),
            (
                "pub(in crate::store) async fn put(key: u32)",
                LangId::Rust,
                "key",
            ),
            (
                "pub fn run<'a, F: Fn(u32, Vec<Vec<u8>>) -> u32>(f: F, value: &'a str)",
                LangId::Rust,
                "f,value",
            ),
            ("fn run<F>(f: F) where F: Fn(u32)", LangId::Rust, "f"),
            (
                "func (s *Store) Put(key string, ttl int)",
                LangId::Go,
                "key,ttl",
            ),
            ("func (Store) Put(key string)", LangId::Go, "key"),
            (
                "func Map[T interface{ Key(n int) T }](items []T, size int)",
                LangId::Go,
                "items,size",
            ),
            (
                "def put[T: (int, str)](key: T, ttl=0):",
                LangId::Python,
                "key,ttl",
            ),
            (
                "@cache(size=3)\ndef put(key, /, ttl):",
                LangId::Python,
                "key,ttl",
            ),
            (
                "function run<T extends (x: number) => void>(task: T, count: number)",
                LangId::TypeScript,
                "task,count",
            ),
            ("bool operator<(Key)", LangId::Cpp, "Key"),
            ("bool operator< <Item>(Key)", LangId::Cpp, "Key"),
            ("Out& operator<<(Key)", LangId::Cpp, "Key"),
            ("def <=>(other)", LangId::Ruby, "other"),
            ("var put = func(key int) (int, error)", LangId::Go, "key"),
            (
                "fn put(\n    key: u32, // the key, not the value\n    /* seconds */ ttl: u32,\n)",
                LangId::Rust,
                "key,ttl",
            ),
        ] {
            assert_eq!(names(signature, lang).join(","), expected, "{signature}");
        }
    }

    #[test]
    fn a_method_declares_its_receiver_apart_from_its_parameters() {
        for (signature, lang, receiver) in [
            ("fn put(&self, key: u32)", LangId::Rust, Some("self")),
            ("fn put(&'a mut self, key: u32)", LangId::Rust, Some("self")),
            (
                "fn put(self: Arc<Self>, key: u32)",
                LangId::Rust,
                Some("self"),
            ),
            ("fn put(selfish: u32, key: u32)", LangId::Rust, None),
            ("def put(self, key):", LangId::Python, Some("self")),
            ("func (s *Store) Put(key int)", LangId::Go, Some("s")),
            ("func (Store) Put(key int)", LangId::Go, Some("_")),
            ("func Put(key int)", LangId::Go, None),
            (
                "function put(this: Store, key: number)",
                LangId::TypeScript,
                Some("this"),
            ),
            (
                "function put(thisOne: Store, key: number)",
                LangId::Tsx,
                None,
            ),
        ] {
            let list = parameter_list(signature, lang).unwrap();
            assert_eq!(list.receiver.as_deref(), receiver, "{signature}");
            assert_eq!(list.names.last().map(String::as_str), Some("key"));
        }
    }

    #[test]
    fn a_declaration_without_a_complete_list_names_no_parameters() {
        for (signature, lang) in [
            ("pub(crate) fn put(", LangId::Rust),
            ("pub(crate) const LIMIT: usize = max(1, 2);", LangId::Rust),
            ("class Store(Base):", LangId::Python),
            ("@cache(size=3)", LangId::Python),
            ("const limit = 42", LangId::TypeScript),
            (
                "function run<T extends (x: number) => void,",
                LangId::TypeScript,
            ),
            ("pub fn run<F: Fn(u32) -> u32,", LangId::Rust),
        ] {
            assert_eq!(parameter_list(signature, lang), None, "{signature}");
        }
    }

    #[test]
    fn a_list_continues_below_only_when_the_text_stops_before_its_end() {
        for (signature, lang, continues) in [
            ("function middle(", LangId::TypeScript, true),
            ("function middle(first: number,", LangId::TypeScript, true),
            ("function middle<", LangId::TypeScript, true),
            (
                "function middle<T extends (arg: number) => void,",
                LangId::TypeScript,
                true,
            ),
            ("pub(crate) fn put(", LangId::Rust, true),
            ("func Map[", LangId::Go, true),
            ("static int", LangId::C, true),
            ("function middle(first: number)", LangId::TypeScript, false),
            ("const run = value =>", LangId::TypeScript, false),
            ("def run", LangId::Ruby, false),
        ] {
            assert_eq!(
                parameters_continue_below(signature, lang),
                continues,
                "{signature}"
            );
        }
    }
}

use std::ops::{ControlFlow, Range};

use crate::parser::LangId;

/// A copied declaration can start with visibility or function modifiers.
/// Strip them only when followed by that language's declaration keyword.
pub(super) fn strip_prefix(query: &str, lang: Option<LangId>) -> Option<&str> {
    let lang = lang?;
    if !matches!(
        lang,
        LangId::Rust | LangId::TypeScript | LangId::Tsx | LangId::Swift
    ) {
        return None;
    }
    let mut name = query;
    let mut modifiers = Vec::new();
    loop {
        // Swift initializers start directly with `init(`, not `func init(`.
        if lang == LangId::Swift && !modifiers.is_empty() && name.starts_with("init(") {
            return Some(name);
        }
        let word_end = name.find(|ch: char| !ch.is_ascii_lowercase())?;
        let (word, mut rest) = name.split_at(word_end);
        if lang == LangId::Rust && word == "pub" {
            if let Some(visibility) = rest.strip_prefix('(') {
                let (scope, after_visibility) = visibility.split_once(')')?;
                if !matches!(scope, "crate" | "super" | "self") && !scope.starts_with("in ") {
                    return None;
                }
                rest = after_visibility;
            }
        }
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        name = rest.trim_start();
        if lang == LangId::Rust && word == "extern" && name.starts_with('"') {
            let abi_end = quoted_segment_len(name, '"')?;
            name = &name[abi_end..];
            if !name.starts_with(char::is_whitespace) {
                return None;
            }
            name = name.trim_start();
        }
        match (lang, word) {
            (LangId::Rust, "fn")
            | (LangId::TypeScript | LangId::Tsx, "function")
            | (LangId::Swift, "func") => {
                return (!name.is_empty() && !name.starts_with(',')).then_some(name);
            }
            (LangId::Rust, "pub" | "const" | "async" | "unsafe" | "extern")
            | (LangId::TypeScript | LangId::Tsx, "export" | "default" | "declare" | "async")
            | (
                LangId::Swift,
                "public" | "open" | "internal" | "private" | "fileprivate" | "package" | "static"
                | "class" | "mutating" | "nonmutating" | "override" | "convenience" | "required",
            ) if !modifiers.contains(&word) => modifiers.push(word),
            _ => return None,
        }
    }
}

/// A pasted declaration split into the requested name and its parameter text.
pub(super) struct Declaration<'a> {
    /// The name before the parameter list, with generic clauses removed. Its
    /// last segment is always the requested member, never only its owner.
    name: String,
    /// The text from the parameter list's opening `(` to the end of the query.
    pub(super) parameters: Option<&'a str>,
}

impl Declaration<'_> {
    pub(super) fn member(&self) -> &str {
        self.name.trim_end()
    }

    pub(super) fn without_generics(&self) -> String {
        format!("{}{}", self.name, self.parameters.unwrap_or_default())
    }
}

/// Splits a pasted declaration at its first top-level `(` and removes the
/// generic clauses before it. The parameter text may be incomplete.
///
/// Returns `None` when the name cannot be scanned: guessing there could
/// drop the member and leave its owner, and a miss is better than the owner.
/// A name may stop inside a generic clause (`Session::task<T`), because no
/// later segment can be lost. That is refused if the open clause already
/// closed a nested clause before a path separator (`Foo<N < 2>::bar`), since
/// a comparison was then probably counted as a generic opener.
pub(super) fn parse(query: &str) -> Option<Declaration<'_>> {
    let collected = collect_name(query, true);
    match collected.result {
        Ok(()) => {}
        Err(ScanError::OpenGeneric)
            if !closes_before_separator(&query[collected.clause_start..]) => {}
        Err(_) => return None,
    }
    let declaration = Declaration {
        name: collected.name,
        parameters: collected.parameters.map(|start| &query[start..]),
    };
    (!declaration.member().is_empty()).then_some(declaration)
}

fn closes_before_separator(clause: &str) -> bool {
    clause.match_indices('>').any(|(i, _)| {
        let rest = clause[i + 1..].trim_start();
        rest.starts_with('.') || rest.starts_with("::")
    })
}

struct CollectedName {
    name: String,
    parameters: Option<usize>,
    clause_start: usize,
    result: Result<(), ScanError>,
}

fn collect_name(text: &str, cut_parameters: bool) -> CollectedName {
    let mut name = String::new();
    let mut parameters = None;
    let mut clause_start = 0;
    let mut in_clause = false;
    let result = scan(text, |span, token| {
        match token {
            Token::Generic => {
                if !in_clause {
                    let kept = name.trim_end().len();
                    name.replace_range(kept.., "");
                    clause_start = span.start;
                    in_clause = true;
                }
                return ControlFlow::Continue(());
            }
            Token::TopLevel('(') if cut_parameters => {
                parameters = Some(span.start);
                return ControlFlow::Break(());
            }
            Token::QuotedName => name.push_str(&quoted_name(&text[span])),
            Token::TopLevel(_) | Token::Other => name.push_str(&text[span]),
        }
        in_clause = false;
        ControlFlow::Continue(())
    });
    CollectedName {
        name,
        parameters,
        clause_start,
        result,
    }
}

// A quoted segment such as `'updateScene<U>()'` is a member name, so its
// generic clauses are removed like any other. Its parentheses are part of
// the name, not a parameter list. Text that cannot be scanned stays as is.
fn quoted_name(quoted: &str) -> String {
    let (quote, inner) = (&quoted[..1], &quoted[1..quoted.len() - 1]);
    let collected = collect_name(inner, false);
    let inner = match collected.result {
        Ok(()) => &collected.name,
        Err(_) => inner,
    };
    format!("{quote}{inner}{quote}")
}

enum Token {
    Generic,
    TopLevel(char),
    QuotedName,
    Other,
}

#[derive(Debug, PartialEq)]
enum ScanError {
    /// A closer without its opener, or an unterminated literal or group.
    Malformed,
    /// The input ended inside a generic clause, with nothing else open
    /// outside it.
    OpenGeneric,
}

// Callers only trust the visited spans up to an error. `visit` can stop the
// scan early; the scan is then successful.
fn scan(
    raw: &str,
    mut visit: impl FnMut(Range<usize>, Token) -> ControlFlow<()>,
) -> Result<(), ScanError> {
    let mut groups = Vec::new();
    let mut angles = 0usize;
    let mut previous = '\0';
    let mut segment_start = true;
    let mut tail = raw;
    while let Some(ch) = tail.chars().next() {
        let start = raw.len() - tail.len();
        let top_level = angles == 0 && groups.is_empty();
        // Quotes that open a path segment (`api."updateScene()"`) delimit a
        // name. Elsewhere, for example inside a generic clause, they are
        // literals whose delimiters must not count.
        let quoted = if top_level && segment_start {
            quoted_segment_len(tail, ch)
        } else {
            None
        };
        let literal = match quoted {
            Some(len) => Some((len, Token::QuotedName)),
            None => literal_len(tail, ch, previous)
                .map_err(|()| ScanError::Malformed)?
                .map(|len| {
                    let token = if angles > 0 {
                        Token::Generic
                    } else {
                        Token::Other
                    };
                    (len, token)
                }),
        };
        if let Some((len, token)) = literal {
            if visit(start..start + len, token).is_break() {
                return Ok(());
            }
            tail = &tail[len..];
            previous = '\0';
            segment_start = false;
            continue;
        }

        tail = &tail[ch.len_utf8()..];
        let mut token = if angles > 0 {
            Token::Generic
        } else if groups.is_empty() {
            Token::TopLevel(ch)
        } else {
            Token::Other
        };
        match ch {
            '(' => groups.push(')'),
            '[' => groups.push(']'),
            '{' => groups.push('}'),
            ')' | ']' | '}' => {
                if groups.pop() != Some(ch) {
                    return Err(ScanError::Malformed);
                }
            }
            // Inside a group, angles may be comparisons or shifts rather
            // than generic delimiters. Outside a group, arrows are not closers.
            '<' if groups.is_empty() && !tail.starts_with('=') => {
                angles += 1;
                token = Token::Generic;
            }
            '>' if groups.is_empty()
                && !tail.starts_with('=')
                && !matches!(previous, '-' | '=') =>
            {
                angles = angles.checked_sub(1).ok_or(ScanError::Malformed)?;
            }
            _ => {}
        }
        if visit(start..raw.len() - tail.len(), token).is_break() {
            return Ok(());
        }
        // Path separators and batch separators start a new segment.
        segment_start = top_level && (matches!(ch, '.' | ':' | ',') || ch.is_whitespace());
        previous = ch;
    }
    if groups.is_empty() && angles == 0 {
        Ok(())
    } else if angles > 0 {
        // A `<` only counts outside groups, so any group still open here was
        // opened inside the generic clause.
        Err(ScanError::OpenGeneric)
    } else {
        Err(ScanError::Malformed)
    }
}

fn quoted_segment_len(tail: &str, quote: char) -> Option<usize> {
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let mut chars = tail[1..].char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == quote {
            return Some(i + 2);
        }
        if ch == '\\' {
            chars.next();
        }
    }
    None
}

fn literal_len(tail: &str, ch: char, previous: char) -> Result<Option<usize>, ()> {
    if ch == '\'' {
        return Ok(char_literal_len(&tail[1..]));
    }
    if ch == '"' {
        return quoted_segment_len(tail, ch).map(Some).ok_or(());
    }
    if matches!(ch, 'r' | 'b' | 'c') && !(previous.is_alphanumeric() || previous == '_') {
        let prefix = tail.strip_prefix(['b', 'c']).unwrap_or(tail);
        if let Some(rest) = prefix.strip_prefix('r') {
            let after_hashes = rest.trim_start_matches('#');
            if let Some(body) = after_hashes.strip_prefix('"') {
                let hashes = &rest[..rest.len() - after_hashes.len()];
                let (i, _) = body
                    .match_indices('"')
                    .find(|(i, _)| body[i + 1..].starts_with(hashes))
                    .ok_or(())?;
                return Ok(Some(tail.len() - body.len() + i + 1 + hashes.len()));
            }
        }
    }
    Ok(None)
}

fn char_literal_len(body: &str) -> Option<usize> {
    // Require a closing quote immediately after a scalar or escape. A Rust
    // lifetime like `'a` is not a literal and must not hide later delimiters.
    let end = if let Some(hex) = body.strip_prefix("\\u{") {
        4 + hex.find('}')?
    } else if body.starts_with("\\x") {
        4
    } else if let Some(escaped) = body.strip_prefix('\\') {
        1 + escaped.chars().next()?.len_utf8()
    } else {
        body.chars().next()?.len_utf8()
    };
    body.get(end..)?.starts_with('\'').then_some(end + 2)
}

/// Splits a batch at top-level commas and whitespace outside a declaration
/// prefix. From the first entry the scanner cannot finish, the rest uses the
/// more tolerant splitter without changing the entries already split.
pub(super) fn split_symbol_string(raw: &str, lang: Option<LangId>) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = None;
    let mut name_start = 0;
    // Everything before this offset belongs to entries that closed cleanly.
    let mut completed = 0;
    let result = scan(raw, |span, token| {
        if matches!(token, Token::TopLevel(ch) if ch == ',' || ch.is_whitespace()) {
            if span.start < name_start {
                return ControlFlow::Continue(());
            }
            if let Some(segment_start) = start.take() {
                names.push(raw[segment_start..span.start].to_string());
            }
            completed = span.end;
        } else {
            start.get_or_insert_with(|| {
                name_start = declaration_name_start(raw, span.start, lang);
                span.start
            });
        }
        ControlFlow::Continue(())
    });
    match result {
        Ok(()) => names.extend(start.map(|segment_start| raw[segment_start..].to_string())),
        Err(_) => names.extend(split_legacy(&raw[completed..], lang)),
    }
    names
}

fn declaration_name_start(raw: &str, start: usize, lang: Option<LangId>) -> usize {
    strip_prefix(&raw[start..], lang).map_or(start, |name| raw.len() - name.len())
}

// The original splitter tolerates unmatched delimiters. It splits whatever
// remains from the first entry the stricter scanner cannot balance.
fn split_legacy(raw: &str, lang: Option<LangId>) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = None;
    let mut name_start = 0;
    let (mut parentheses, mut brackets, mut angles) = (0usize, 0usize, 0usize);

    for (index, ch) in raw.char_indices() {
        if index < name_start {
            continue;
        }
        let nested = parentheses > 0 || brackets > 0 || angles > 0;
        if !nested && (ch == ',' || ch.is_whitespace()) {
            if let Some(segment_start) = start.take() {
                let name = raw[segment_start..index].trim();
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
            continue;
        }

        start.get_or_insert_with(|| {
            name_start = declaration_name_start(raw, index, lang);
            index
        });
        if index < name_start {
            continue;
        }
        match ch {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            '<' => angles += 1,
            '>' => angles = angles.saturating_sub(1),
            _ => {}
        }
    }

    if let Some(segment_start) = start {
        let name = raw[segment_start..].trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::{parse, LangId};

    fn split_symbol_string(raw: &str) -> Vec<String> {
        super::split_symbol_string(raw, None)
    }

    #[test]
    fn batches_keep_declaration_prefixes_with_their_names() {
        for (lang, raw, expected) in [
            (
                LangId::Rust,
                r#"inspect, pub(crate) unsafe extern "C" fn run(worker: Arc<Worker>) poll async"#,
                vec![
                    "inspect",
                    r#"pub(crate) unsafe extern "C" fn run(worker: Arc<Worker>)"#,
                    "poll",
                    "async",
                ],
            ),
            (
                LangId::Rust,
                r#"inspect), pub(in crate::worker) extern "C-unwind" fn run(worker:"#,
                vec![
                    "inspect)",
                    r#"pub(in crate::worker) extern "C-unwind" fn run(worker:"#,
                ],
            ),
            (
                LangId::Rust,
                "pub, fn, inspect pub fn",
                vec!["pub", "fn", "inspect", "pub", "fn"],
            ),
            (
                LangId::Swift,
                "public override func inspect() open func run(_ worker: Worker",
                vec![
                    "public override func inspect()",
                    "open func run(_ worker: Worker",
                ],
            ),
            (
                LangId::Swift,
                "open close, private, internal convenience init(using:",
                vec![
                    "open",
                    "close",
                    "private",
                    "internal convenience init(using:",
                ],
            ),
            (
                LangId::TypeScript,
                "inspect export default async function run(worker: Worker), default",
                vec![
                    "inspect",
                    "export default async function run(worker: Worker)",
                    "default",
                ],
            ),
        ] {
            assert_eq!(
                super::split_symbol_string(raw, Some(lang)),
                expected,
                "{raw}"
            );
        }
    }

    fn without_generics(query: &str) -> Option<String> {
        parse(query).map(|declared| declared.without_generics())
    }

    fn member(query: &str) -> Option<String> {
        parse(query).map(|declared| declared.member().to_owned())
    }

    #[test]
    fn keeps_members_after_quoted_brackets_in_generic_arguments() {
        for query in [
            "Buffer<{ '[' }>::run()",
            "Buffer<{ ']' }>::run()",
            r#"Buffer<{ "(" }>::run()"#,
        ] {
            assert_eq!(
                without_generics(query).as_deref(),
                Some("Buffer::run()"),
                "{query}"
            );
        }
    }

    #[test]
    fn skips_delimiters_in_literals_but_not_after_lifetimes() {
        for delimiter in ['(', ')', '[', ']', '{', '}', '<', '>', ',', ' '] {
            for literal in [format!("'{delimiter}'"), format!("\"{delimiter}\"")] {
                let query = format!("Buffer<{{ {literal} }}>::run()");
                assert_eq!(without_generics(&query).as_deref(), Some("Buffer::run()"));
                assert_eq!(
                    split_symbol_string(&format!("{query}, inspect")),
                    [query.as_str(), "inspect"],
                    "{query}"
                );
            }
        }
        for query in [
            r#"Buffer<{ '\'' }>::run()"#,
            r#"Buffer<{ '\u{005d}' }>::run()"#,
            r#"Buffer<{ 'é' }>::run()"#,
            r#"Buffer<{ "\"([<" }>::run()"#,
            r###"Buffer<{ r##""#( [ <"## }>::run()"###,
            "Buffer<'a, 'static>::run()",
        ] {
            assert_eq!(
                without_generics(query).as_deref(),
                Some("Buffer::run()"),
                "{query}"
            );
            assert_eq!(
                split_symbol_string(&format!("{query} inspect")),
                [query, "inspect"]
            );
        }
        assert_eq!(
            split_symbol_string(r#"run("("), inspect"#),
            [r#"run("(")"#, "inspect"]
        );
    }

    #[test]
    fn strips_generics_before_incomplete_parameter_lists() {
        // The parameter text may stop anywhere; the name before it is
        // complete, so its generic clauses can still be removed.
        for (query, expected, parameters) in [
            ("Buffer<T>::run(", "Buffer::run", "("),
            ("Buffer<T>::run())", "Buffer::run", "())"),
            ("Buffer<T>::run([)", "Buffer::run", "([)"),
            ("Buffer<T>::run() }", "Buffer::run", "() }"),
            ("Buffer<T>::run(\"[)", "Buffer::run", "(\"[)"),
            ("Buffer<T>::run(r#\"[)", "Buffer::run", "(r#\"[)"),
            ("Map<K, V>.get(key", "Map.get", "(key"),
            ("Map<K, V>::get(key: &K", "Map::get", "(key: &K"),
            (
                "std::vector<int>::push_back(const int&",
                "std::vector::push_back",
                "(const int&",
            ),
            (
                "Session.task<T>(for input: String",
                "Session.task",
                "(for input: String",
            ),
            ("Buffer<{ N << 2 }>::run(", "Buffer::run", "("),
        ] {
            let declared = parse(query).unwrap_or_else(|| panic!("{query}"));
            assert_eq!(declared.member(), expected, "{query}");
            assert_eq!(declared.parameters, Some(parameters), "{query}");
        }
    }

    #[test]
    fn retries_never_fall_back_to_the_owner() {
        // A name part that cannot be scanned gets no retry. Cutting at its
        // first `<` would leave only `Buffer` or `Foo`, the member's owner.
        for query in [
            "Buffer<T>>::run()",
            "Buffer<T>>::run(",
            "Buffer<]>::run()",
            "Buffer<([)]>::run()",
            "Buffer<\"x>::run()",
            "Buffer<T>::run]",
            "Foo<N < 2>::bar",
            "Foo<N < 2>::bar(",
            "Foo<N < 2> . bar",
        ] {
            assert_eq!(member(query), None, "{query}");
        }
    }

    #[test]
    fn names_ending_inside_a_generic_clause_keep_their_member() {
        // No segment can follow an open clause, so the text before it ends
        // with the requested member.
        for (query, expected) in [
            ("Session::task<T", "Session::task"),
            (
                "DataResponse._response<Serializer",
                "DataResponse._response",
            ),
            ("runtime::task::run<", "runtime::task::run"),
            ("parse<T: std::str::FromStr", "parse"),
            ("Buffer<T>::run<U: Fn(A, B", "Buffer::run"),
            ("Buffer<{ T >", "Buffer"),
            ("make<T: Into<String>, U", "make"),
        ] {
            assert_eq!(member(query).as_deref(), Some(expected), "{query}");
        }
    }

    #[test]
    fn quoted_segments_are_names_in_both_quote_styles() {
        for (query, expected) in [
            (r#"api."updateScene<U>()""#, r#"api."updateScene()""#),
            ("api.'updateScene<U>()'", "api.'updateScene()'"),
            (r#"api::"updateScene()""#, r#"api::"updateScene()""#),
            ("obj.'x'", "obj.'x'"),
            (r#"obj."x""#, r#"obj."x""#),
            ("'update scene'", "'update scene'"),
            (r#""a<b"(value"#, r#""a<b""#),
        ] {
            assert_eq!(member(query).as_deref(), Some(expected), "{query}");
        }
        // The parentheses inside a quoted segment are part of its name.
        let declared = parse(r#"api."updateScene()"(scene"#).unwrap();
        assert_eq!(declared.member(), r#"api."updateScene()""#);
        assert_eq!(declared.parameters, Some("(scene"));
        assert_eq!(
            split_symbol_string(r#"api."update scene", obj.'a, b' inspect"#),
            [r#"api."update scene""#, "obj.'a, b'", "inspect"]
        );
    }

    #[test]
    fn batches_keep_clean_entries_before_a_malformed_one() {
        // Entries that close cleanly are never split again. Only the rest
        // of the input, from the first malformed entry, uses the old splitter.
        for suffix in [
            "inspect(",
            "inspect)",
            "[inspect",
            "inspect]",
            "{inspect",
            "inspect}",
            "inspect<T",
            "inspect>",
            "inspect([)]",
            "inspect(\"",
            "inspect(r#\"",
        ] {
            let raw = format!("Buffer<{{ '>' }}>::run(), {suffix}");
            assert_eq!(
                split_symbol_string(&raw),
                ["Buffer<{ '>' }>::run()", suffix],
                "{raw}"
            );
        }
        assert_eq!(
            split_symbol_string("Buffer<{ N << 2 }>::run() inspect("),
            ["Buffer<{ N << 2 }>::run()", "inspect("]
        );
        // A malformed middle entry hands itself and the rest to the old
        // splitter, which still separates the later entries.
        assert_eq!(
            split_symbol_string("inspect, Buffer<T>>::run() run, Buffer<{ '>' }>::run()"),
            [
                "inspect",
                "Buffer<T>>::run()",
                "run",
                "Buffer<{ '>'",
                "}>::run()"
            ]
        );
    }

    #[test]
    fn keeps_members_after_shifts_in_generic_arguments() {
        for (query, expected) in [
            ("Buffer<{ N << 2 }>::run()", "Buffer::run()"),
            ("Buffer<{ N >> 1 }>::run()", "Buffer::run()"),
            ("Foo<(1 << 2)>::bar", "Foo::bar"),
            ("std::array<int, (N >> 1)>::size", "std::array::size"),
            ("Buffer<[u8; { N >> 1 }]>::run()", "Buffer::run()"),
            (
                "Buffer<{ if N <= 2 { N } else { N >> 1 } }>::run()",
                "Buffer::run()",
            ),
        ] {
            assert_eq!(
                without_generics(query).as_deref(),
                Some(expected),
                "{query}"
            );
        }
    }

    #[test]
    fn keeps_members_after_arrows_and_comparisons_in_generics() {
        for (query, expected) in [
            ("Factory<fn() -> Vec<T>>::make()", "Factory::make()"),
            ("Factory<(x: T) => U>.make()", "Factory.make()"),
            ("Foo<N <= 2>::bar", "Foo::bar"),
            ("Foo<N >= 2>::bar", "Foo::bar"),
        ] {
            assert_eq!(
                without_generics(query).as_deref(),
                Some(expected),
                "{query}"
            );
        }
    }
}

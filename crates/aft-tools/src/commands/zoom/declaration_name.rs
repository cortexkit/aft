use std::ops::Range;

pub(super) fn base_name(query: &str) -> Option<&str> {
    query.find(['(', '<']).map(|end| &query[..end])
}

enum Token {
    Generic,
    TopLevel(char),
    Other,
}

// Callers only use the visited spans if the whole input was balanced.
fn scan(raw: &str, mut visit: impl FnMut(Range<usize>, Token)) -> Result<(), ()> {
    let mut groups = Vec::new();
    let mut angles = 0usize;
    let mut previous = '\0';
    let mut tail = raw;
    while let Some(ch) = tail.chars().next() {
        let start = raw.len() - tail.len();
        if let Some(len) = literal_len(tail, ch, previous)? {
            let token = if angles > 0 {
                Token::Generic
            } else {
                Token::Other
            };
            visit(start..start + len, token);
            tail = &tail[len..];
            previous = '\0';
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
                    return Err(());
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
                angles = angles.checked_sub(1).ok_or(())?;
            }
            _ => {}
        }
        visit(start..raw.len() - tail.len(), token);
        previous = ch;
    }
    (groups.is_empty() && angles == 0).then_some(()).ok_or(())
}

fn literal_len(tail: &str, ch: char, previous: char) -> Result<Option<usize>, ()> {
    if ch == '\'' {
        return Ok(char_literal_len(&tail[1..]));
    }
    if ch == '"' {
        let mut chars = tail[1..].char_indices();
        while let Some((i, ch)) = chars.next() {
            match ch {
                '"' => return Ok(Some(i + 2)),
                '\\' => {
                    chars.next();
                }
                _ => {}
            }
        }
        return Err(());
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

pub(super) fn without_generics(query: &str) -> Option<String> {
    if !query[base_name(query)?.len()..].starts_with('<') {
        return None;
    }
    let mut name = String::new();
    let mut stripped = false;
    let mut copied_parameters = false;
    let result = scan(query, |span, token| {
        if copied_parameters {
            return;
        }
        match token {
            Token::Generic => {
                if !stripped {
                    name.truncate(name.trim_end().len());
                    stripped = true;
                }
            }
            Token::TopLevel('(') => {
                name.push_str(&query[span.start..]);
                copied_parameters = true;
            }
            _ => name.push_str(&query[span]),
        }
    });
    Some(if result.is_ok() {
        name
    } else {
        query.to_owned()
    })
}

pub(super) fn split_symbol_string(raw: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = None;
    let result = scan(raw, |span, token| {
        if matches!(token, Token::TopLevel(ch) if ch == ',' || ch.is_whitespace()) {
            if let Some(segment_start) = start.take() {
                names.push(raw[segment_start..span.start].to_string());
            }
        } else {
            start.get_or_insert(span.start);
        }
    });
    if result.is_err() {
        return split_legacy(raw);
    }
    if let Some(segment_start) = start {
        names.push(raw[segment_start..].to_string());
    }
    names
}

// The original splitter tolerates unmatched delimiters. Keep its exact
// behavior when the stricter scanner cannot balance an input.
fn split_legacy(raw: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = None;
    let (mut parentheses, mut brackets, mut angles) = (0usize, 0usize, 0usize);

    for (index, ch) in raw.char_indices() {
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

        start.get_or_insert(index);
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
    use super::{split_symbol_string, without_generics};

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
    fn keeps_original_name_when_any_delimiter_is_unbalanced() {
        for query in [
            "Buffer<T",
            "Buffer<T>>::run()",
            "Buffer<{ T >",
            "Buffer<]>::run()",
            "Buffer<([)]>::run()",
            "Buffer<T>::run(",
            "Buffer<T>::run())",
            "Buffer<T>::run([)",
            "Buffer<T>::run() }",
            "Buffer<T>::run(\"[)",
            "Buffer<T>::run(r#\"[)",
        ] {
            assert_eq!(without_generics(query).as_deref(), Some(query), "{query}");
        }
    }

    #[test]
    fn malformed_batches_keep_legacy_splits_even_before_the_error() {
        // The new scanner would keep each quoted `>` inside `Buffer`.
        // An error anywhere must discard that split for the whole batch.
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
                ["Buffer<{ '>'", "}>::run()", suffix],
                "{raw}"
            );
        }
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

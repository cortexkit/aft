pub(super) fn base_name(query: &str) -> Option<&str> {
    query.find(['(', '<']).map(|end| &query[..end])
}

#[derive(Default)]
pub(super) struct GenericClause {
    depth: usize,
    groups: Vec<char>,
    previous: char,
}

impl GenericClause {
    /// Consume one character if it belongs to a generic clause, including its angles.
    pub(super) fn consume(&mut self, ch: char, next: Option<char>) -> bool {
        if self.depth == 0 {
            if ch != '<' {
                return false;
            }
            self.depth = 1;
        } else {
            // Grouped arguments can contain shifts and comparisons. Their
            // angles cannot close or deepen the enclosing generic clause.
            match ch {
                '{' => self.groups.push('}'),
                '(' => self.groups.push(')'),
                '[' => self.groups.push(']'),
                _ if self.groups.last() == Some(&ch) => {
                    self.groups.pop();
                }
                _ if !self.groups.is_empty() => {}
                '<' if next != Some('=') => self.depth += 1,
                '>' if next != Some('=') && !matches!(self.previous, '-' | '=') => self.depth -= 1,
                _ => {}
            }
        }
        self.previous = ch;
        true
    }
}

pub(super) fn without_generics(query: &str) -> Option<String> {
    let base = base_name(query)?;
    let suffix = &query[base.len()..];
    if !suffix.starts_with('<') {
        return None;
    }
    let mut name = base.trim_end().to_owned();
    let mut generic = GenericClause::default();
    let mut chars = suffix.char_indices().peekable();
    // Keep owners and parameter labels after each clause. A missing `>` at
    // the end means the pasted name stopped partway through that clause.
    while let Some((offset, ch)) = chars.next() {
        if generic.consume(ch, chars.peek().map(|&(_, next)| next)) {
            continue;
        }
        if ch == '(' {
            name.push_str(&suffix[offset..]);
            break;
        }
        name.push(ch);
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::without_generics;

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

pub(super) fn base_name(query: &str) -> Option<&str> {
    query.find(['(', '<']).map(|end| &query[..end])
}

pub(super) fn without_generics(query: &str) -> Option<String> {
    let base = base_name(query)?;
    let suffix = query[base.len()..].strip_prefix('<')?;
    let mut name = base.trim_end().to_owned();
    let mut depth = 1usize;
    let mut previous = '<';
    // Keep owners and parameter labels after each clause. A missing `>` at
    // the end means the pasted name stopped partway through that clause.
    for (offset, ch) in suffix.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' if depth > 0 && !matches!(previous, '-' | '=') => depth -= 1,
            '(' if depth == 0 => {
                name.push_str(&suffix[offset..]);
                return Some(name);
            }
            _ if depth == 0 => name.push(ch),
            _ => {}
        }
        previous = ch;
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
        ] {
            assert_eq!(without_generics(query).as_deref(), Some(expected), "{query}");
        }
    }
}

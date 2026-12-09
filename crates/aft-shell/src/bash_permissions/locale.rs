pub(super) fn is_locale_name(name: &str) -> bool {
    name == "LANG" || name.starts_with("LC_")
}

// ASCII bytes remain distinct under C/POSIX and UTF-8. Require a locale name,
// not a path or a modifier whose encoding the scanner cannot determine.
pub(crate) fn safe_literal(value: &str) -> bool {
    matches!(value, "C" | "POSIX")
        || value.rsplit_once('.').is_some_and(|(locale, encoding)| {
            !locale.is_empty()
                && locale
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && (encoding.eq_ignore_ascii_case("UTF-8") || encoding.eq_ignore_ascii_case("utf8"))
        })
}

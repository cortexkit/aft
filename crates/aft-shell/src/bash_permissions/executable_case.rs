use std::borrow::Cow;
use std::ops::Range;

// macOS volumes and Windows file systems are case-insensitive by default, so a
// program runs under any letter-case spelling of its name.
pub(super) const FOLD_EXECUTABLE_CASE: bool = cfg!(any(target_os = "macos", windows));

pub(super) fn basename(word: &str) -> &str {
    if cfg!(windows) {
        word.rsplit(['/', '\\']).next().unwrap_or(word)
    } else {
        word.rsplit('/').next().unwrap_or(word)
    }
}

pub(super) fn fold_basename(word: &str, fold: bool) -> Cow<'_, str> {
    let basename = basename(word);
    if !fold || !basename.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Cow::Borrowed(word);
    }
    let mut folded = word.to_owned();
    folded[word.len() - basename.len()..].make_ascii_lowercase();
    Cow::Owned(folded)
}

pub(super) fn host_patterns(source: &str, head: Option<Range<usize>>, fold: bool) -> Vec<String> {
    if let Some(head) = head.filter(|_| fold) {
        let word = &source[head.clone()];
        if let Cow::Owned(folded) = fold_basename(word, fold) {
            // Rewrite only literal executable words, not variable names or
            // command substitutions used to compute an executable at runtime.
            if crate::bash_parse::parse(word).is_some_and(|parsed| {
                parsed.args.len() == 1 && parsed.appends_to.is_none() && parsed.heredoc.is_none()
            }) {
                let mut normalized = source.to_owned();
                normalized.replace_range(head, &folded);
                // The host also checks the original spelling, so normalization
                // can't discard a deny rule that matches only that spelling.
                return vec![normalized.trim().to_owned(), source.trim().to_owned()];
            }
        }
    }
    vec![source.trim().to_owned()]
}

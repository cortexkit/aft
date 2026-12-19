//! Paths written inside an option word.
//!
//! GNU `cp`, `mv`, `ln` and `install` take their target folder as
//! `-t DIR`, `-tDIR` (also at the end of a cluster such as `-vtDIR`),
//! `--target-directory=DIR` or any unambiguous abbreviation of that long
//! option (`--target-dir=DIR`, `--t=DIR`), and read options after operands
//! too. `touch -rFILE`, `touch --reference=FILE` and `chmod`/`chown
//! --reference=FILE` read the named file. A value in a separate word is
//! already an operand for the scan; this finds the ones attached to the
//! option.

/// The value of a path option, as the scan should check it.
pub(super) enum OptionPath<'a> {
    /// The rest of the word as written (it has an expansion).
    Raw(&'a str),
    /// The value after quote removal.
    Literal(String),
    /// A path option whose value the scan can't separate from the word.
    Unknown,
}

/// The options of `head` that take a path: its short option letters, and
/// its long option names (any prefix of which GNU accepts).
fn path_options(head: &str) -> (&'static [char], &'static [&'static str]) {
    match head {
        "cp" | "mv" | "ln" | "install" => (&['t'], &["target-directory"]),
        "touch" => (&['r'], &["reference"]),
        "chmod" | "chown" => (&[], &["reference"]),
        _ => (&[], &[]),
    }
}

/// Short options of `head` whose value (attached, or the next word) is not
/// a path, so the rest of a cluster after one of them is that value.
fn value_options(head: &str) -> &'static [char] {
    match head {
        "cp" | "mv" | "ln" => &['S'],
        "install" => &['S', 'm', 'o', 'g'],
        "touch" => &['d', 't'],
        "mkdir" => &['m'],
        _ => &[],
    }
}

/// Where the path value starts in the option word `word` (after quote
/// removal) of `head`, when the word carries one.
fn value_start(head: &str, word: &str) -> Option<usize> {
    let (short, long) = path_options(head);
    if let Some(rest) = word.strip_prefix("--") {
        let (name, _) = rest.split_once('=')?;
        let known = !name.is_empty() && long.iter().any(|option| option.starts_with(name));
        return known.then_some(2 + name.len() + 1);
    }
    let rest = word.strip_prefix('-')?;
    let values = value_options(head);
    for (index, flag) in rest.char_indices() {
        if short.contains(&flag) {
            let start = 1 + index + flag.len_utf8();
            // `-t` alone takes the next word, which is an operand already.
            return (start < word.len()).then_some(start);
        }
        if values.contains(&flag) {
            return None;
        }
    }
    None
}

/// The path values attached to option words of the command `parts`
/// (`head` first, then its words as written), up to `--`.
pub(super) fn option_paths<'a>(head: &str, words: &[&'a str]) -> Vec<OptionPath<'a>> {
    let mut out = Vec::new();
    for &raw in words {
        let decoded = crate::bash_parse::decode_literal_word(raw);
        let text = decoded.clone().unwrap_or_else(|| super::scan::unquote(raw));
        if text == "--" {
            break;
        }
        if !text.starts_with('-') {
            continue;
        }
        let Some(start) = value_start(head, &text) else {
            continue;
        };
        match decoded {
            Some(word) => out.push(OptionPath::Literal(word[start..].to_owned())),
            // The option part is plain text in the word as written, so the
            // rest of it is the value with its quotes and expansions.
            None if raw.is_char_boundary(start) && raw[..start] == text[..start] => {
                out.push(OptionPath::Raw(&raw[start..]))
            }
            None => out.push(OptionPath::Unknown),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{option_paths, OptionPath};

    fn values(head: &str, words: &[&str]) -> Vec<String> {
        option_paths(head, words)
            .into_iter()
            .map(|path| match path {
                OptionPath::Raw(raw) => format!("raw:{raw}"),
                OptionPath::Literal(text) => text,
                OptionPath::Unknown => "unknown".to_owned(),
            })
            .collect()
    }

    #[test]
    fn attached_path_values_are_found() {
        assert_eq!(values("cp", &["-t../other", "rc"]), ["../other"]);
        assert_eq!(values("cp", &["-vt../other", "rc"]), ["../other"]);
        assert_eq!(values("cp", &["-t\"../other\"", "rc"]), ["../other"]);
        assert_eq!(values("cp", &["-t$'..'/other", "rc"]), ["../other"]);
        assert_eq!(values("cp", &["rc", "--target-directory=../o"]), ["../o"]);
        assert_eq!(values("cp", &["--target-dir=../o", "rc"]), ["../o"]);
        assert_eq!(values("mv", &["--t=../o", "rc"]), ["../o"]);
        assert_eq!(values("cp", &["-t$D/x", "rc"]), ["raw:$D/x"]);
        assert_eq!(values("cp", &["\"-t$D\"", "rc"]), ["unknown"]);
        assert_eq!(values("touch", &["-r../o/f", "x"]), ["../o/f"]);
        assert_eq!(values("chmod", &["--reference=../o/f", "x"]), ["../o/f"]);
        // Values that aren't paths, a separate value word, and `--`.
        assert!(values("cp", &["-S.t", "-t", "../o", "rc"]).is_empty());
        assert!(values("touch", &["-t202401010000", "x"]).is_empty());
        assert!(values("cp", &["--", "-t../o"]).is_empty());
        assert!(values("rm", &["-t../o"]).is_empty());
        assert!(values("cp", &["--suffix=../o", "rc"]).is_empty());
    }
}

//! Interpreters given their code on the command line.
//!
//! `python3 -c CODE`, `perl -e CODE`, `ruby -e CODE`, `node -e CODE` and the
//! like run code the scan doesn't read. Such a command already counts as
//! one that may change any name (see `line_order`); the code can also make
//! symlinks anywhere (`os.symlink`, `symlink`, `File.symlink`,
//! `fs.symlinkSync`), so the link model treats it as a command that makes
//! links where the scan can't tell (see `link_regions`).

/// The interpreter families whose inline-code options are read here.
#[derive(Clone, Copy)]
enum Family {
    Python,
    Perl,
    Ruby,
    /// `node`, `nodejs` and `bun`.
    Node,
    Deno,
    Php,
}

/// The family of the program `head`, by its name: `python3.12` and
/// `perl5.36` are versioned names of `python` and `perl`.
fn family(head: &str) -> Option<Family> {
    let versioned = |base: &str| {
        head.strip_prefix(base)
            .is_some_and(|rest| rest.chars().all(|ch| ch.is_ascii_digit() || ch == '.'))
    };
    if versioned("python") || versioned("pypy") {
        Some(Family::Python)
    } else if versioned("perl") {
        Some(Family::Perl)
    } else if versioned("ruby") {
        Some(Family::Ruby)
    } else if matches!(head, "node" | "nodejs" | "bun") {
        Some(Family::Node)
    } else if head == "deno" {
        Some(Family::Deno)
    } else if versioned("php") {
        Some(Family::Php)
    } else {
        None
    }
}

/// Whether `head` is an interpreter this module reads.
pub(super) fn interpreter(head: &str) -> bool {
    family(head).is_some()
}

/// Whether the interpreter `head`, given `args` (its words as written),
/// runs code written on the command line. The options are read up to the
/// script or module, as the interpreter reads them. A word with an
/// expansion among the options may be the inline-code option itself, so it
/// counts as one, unless its fixed start shows it is no option (a tilde
/// path, or text that doesn't start with `-`).
pub(super) fn runs_inline_code(head: &str, args: &[&str]) -> bool {
    let Some(family) = family(head) else {
        return false;
    };
    let mut args = args.iter();
    while let Some(raw) = args.next() {
        let Some(word) = crate::bash_parse::decode_literal_word(raw) else {
            if raw.starts_with('~') {
                return false;
            }
            let prefix = raw
                .strip_prefix('"')
                .unwrap_or(raw)
                .split(['\'', '"', '$', '`', '\\'])
                .next()
                .unwrap_or_default();
            return prefix.is_empty() || prefix.starts_with('-');
        };
        match word_effect(family, &word) {
            Effect::Inline => return true,
            Effect::Stop => return false,
            Effect::Next => {}
            Effect::SkipValue => {
                args.next();
            }
        }
    }
    false
}

/// What one option word of an interpreter does to the reading.
enum Effect {
    /// The word asks to run inline code.
    Inline,
    /// The word ends the options (a script, a module, `-` or `--`).
    Stop,
    /// The word is an option; read on.
    Next,
    /// The word is an option whose value is the next word.
    SkipValue,
}

fn word_effect(family: Family, word: &str) -> Effect {
    if word == "-" || word == "--" || !word.starts_with('-') {
        // Deno runs inline code with its `eval` subcommand.
        if matches!(family, Family::Deno) && word == "eval" {
            return Effect::Inline;
        }
        return Effect::Stop;
    }
    if let Some(long) = word.strip_prefix("--") {
        return long_effect(family, long);
    }
    let letters = &word[1..];
    match family {
        // Short options bundle; `c` takes the rest as the code, `m` the rest
        // as the module, and `W` and `X` take a value.
        Family::Python => bundle(letters, "c", "m", "WX", "", ""),
        // `-e`/`-E` take the code; `-I` a folder (attached or next word);
        // `-l` and `-0` may be followed by digits; the others listed take
        // the rest of the word.
        Family::Perl => bundle(letters, "eE", "", "I", "iMmCdDxF", "l0"),
        Family::Ruby => bundle(letters, "e", "", "IrCE", "xFKTW", "0"),
        // `-e`, `-p` (print) and `-pe` run inline code; `-r` and `-C` take a
        // value.
        Family::Node => bundle(letters, "ep", "", "rC", "", ""),
        Family::Deno => Effect::Next,
        // `-r`, `-B`, `-R` and `-E` take code; the others listed a value.
        Family::Php => bundle(letters, "rBRE", "", "cdfFzt", "", ""),
    }
}

/// Reads a bundle of short options: `inline` letters take code, `stop`
/// letters end the options, `value` letters take the rest of the word or
/// the next word, `rest` letters take the rest of the word, and `digits`
/// letters take the digits that follow them.
fn bundle(
    letters: &str,
    inline: &str,
    stop: &str,
    value: &str,
    rest: &str,
    digits: &str,
) -> Effect {
    let mut skip_digits = false;
    for (index, letter) in letters.char_indices() {
        // Octal digits only: `e` is a hex digit and an option letter.
        if skip_digits && ('0'..='7').contains(&letter) {
            continue;
        }
        skip_digits = digits.contains(letter);
        if skip_digits {
            continue;
        }
        if inline.contains(letter) {
            return Effect::Inline;
        }
        if stop.contains(letter) {
            return Effect::Stop;
        }
        if value.contains(letter) {
            let attached = index + letter.len_utf8() < letters.len();
            return if attached {
                Effect::Next
            } else {
                Effect::SkipValue
            };
        }
        if rest.contains(letter) {
            return Effect::Next;
        }
    }
    Effect::Next
}

fn long_effect(family: Family, long: &str) -> Effect {
    let (name, attached) = match long.split_once('=') {
        Some((name, _)) => (name, true),
        None => (long, false),
    };
    let (inline, values): (&[&str], &[&str]) = match family {
        Family::Python => (&[], &["check-hash-based-pycs"]),
        Family::Perl | Family::Deno | Family::Php => (&[], &[]),
        Family::Ruby => (
            &[],
            &[
                "enable",
                "disable",
                "encoding",
                "external-encoding",
                "internal-encoding",
            ],
        ),
        Family::Node => (
            &["eval", "print"],
            &[
                "require",
                "import",
                "loader",
                "experimental-loader",
                "conditions",
                "input-type",
                "title",
                "env-file",
                "cwd",
                "preload",
            ],
        ),
    };
    if inline.contains(&name) {
        Effect::Inline
    } else if values.contains(&name) && !attached {
        Effect::SkipValue
    } else {
        Effect::Next
    }
}

#[cfg(test)]
mod tests {
    use super::runs_inline_code;

    fn inline(head: &str, words: &[&str]) -> bool {
        runs_inline_code(head, words)
    }

    #[test]
    fn inline_code_options_are_found() {
        assert!(inline("python3", &["-c", "print(1)"]));
        assert!(inline("python3.12", &["-Bc", "print(1)"]));
        assert!(inline("python", &["-W", "ignore", "-c", "x"]));
        assert!(inline("perl", &["-e", "symlink"]));
        assert!(inline("perl", &["-lne", "print"]));
        assert!(inline("perl", &["-I", "lib", "-E", "say"]));
        assert!(inline("ruby", &["-r", "json", "-e", "x"]));
        assert!(inline("node", &["-e", "x"]));
        assert!(inline("node", &["--eval=x"]));
        assert!(inline("nodejs", &["-pe", "x"]));
        assert!(inline("bun", &["--print", "x"]));
        assert!(inline("deno", &["eval", "x"]));
        assert!(inline("php", &["-r", "x"]));
        // A word with an expansion among the options may be the option.
        assert!(inline("python3", &["$X", "x"]));
        assert!(inline("python3", &["\"$X\"", "x"]));
        assert!(inline("python3", &["-$X", "x"]));
    }

    #[test]
    fn scripts_and_modules_are_not_inline_code() {
        assert!(!inline("python3", &["script.py", "-c", "x"]));
        assert!(!inline("python3", &["-m", "json.tool", "-c"]));
        assert!(!inline("python3", &["-", "-c"]));
        assert!(!inline("python3", &[]));
        assert!(!inline("perl", &["-i.bak", "x.pl"]));
        assert!(!inline("node", &["-r", "-e", "app.js"]));
        assert!(!inline("node", &["app.js", "-e"]));
        assert!(!inline("deno", &["run", "x.ts"]));
        assert!(!inline("python3", &["x.py", "$X"]));
        // A script named with a tilde or a fixed start is no option.
        assert!(!inline("python3", &["~/x.py", "-c"]));
        assert!(!inline("python3", &["tools/$X.py", "-c"]));
        assert!(!inline("cat", &["-c"]));
    }
}

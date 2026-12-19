use super::{bare, Word, Words};

/// Build forms whose extra arguments are data, not code. Keep this separate
/// from the permission model: these forms still need its ordinary question.
pub(super) fn build_tool(name: &str, args: Words<'_>) -> bool {
    let Some(args) = args.iter().map(Word::as_deref).collect::<Option<Vec<_>>>() else {
        return false;
    };
    match (name, args.as_slice()) {
        ("cargo", ["install", options @ ..]) => path_option(options, "--path"),
        ("npm", ["run" | "run-script", script, options @ ..]) if plain_word(script) => {
            path_option(options, "--prefix")
        }
        ("make" | "gmake", args) => plain_make_args(args),
        _ => false,
    }
}

fn path_option(args: &[&str], option: &str) -> bool {
    match args {
        [name, value] => *name == option && plain_word(value),
        [arg] => arg
            .split_once('=')
            .is_some_and(|(name, value)| name == option && plain_word(value)),
        _ => false,
    }
}

fn plain_word(word: &str) -> bool {
    bare(word) && !word.starts_with('-')
}

fn plain_make_args(mut args: &[&str]) -> bool {
    let mut assignment = false;
    while let Some((&arg, rest)) = args.split_first() {
        args = rest;
        if let Some((name, value)) = arg.split_once('=') {
            // Make can expand assignments in a recipe. Only a single plain
            // word is accepted, not a command, expression, or option list.
            if !matches!(name, "CC" | "DESTDIR") || !plain_word(value) {
                return false;
            }
            assignment = true;
        } else if let Some(jobs) = arg.strip_prefix("-j") {
            let digits = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
            if jobs.is_empty() && args.first().is_some_and(|word| digits(word)) {
                args = &args[1..];
            } else if !jobs.is_empty() && !digits(jobs) {
                return false;
            }
        } else if !plain_word(arg) {
            return false;
        }
    }
    assignment
}

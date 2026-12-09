use std::borrow::Cow;

use crate::access_policy::AccessOperation::{self, Read, Write};

pub(super) const COMMANDS: &[&str] = &["cp", "mv", "install", "ln"];

/// The operands of one `cp`, `mv`, `install` or `ln` command, each with the
/// access it needs. `is_link` tells whether an operand, as written, names a
/// symbolic link.
///
/// GNU tools read options anywhere before `--`, while BSD tools (the ones
/// macOS ships) and GNU with `POSIXLY_CORRECT` stop at the first operand and
/// read every later word as an operand. The command is read both ways and
/// each operand gets the stronger access of the two readings, so a word such
/// as `../other` after `-S` counts as the destination BSD writes to.
pub(super) fn classify<'a>(
    head: &str,
    args: impl Iterator<Item = &'a str>,
    unquote: impl Fn(&str) -> String,
    is_link: impl Fn(&str) -> bool,
) -> Vec<(Cow<'a, str>, AccessOperation)> {
    let args: Vec<&'a str> = args.collect();
    let mut operands = read_operands(head, &args, true, &unquote, &is_link);
    for (operand, operation) in read_operands(head, &args, false, &unquote, &is_link) {
        match operands.iter_mut().find(|(known, _)| *known == operand) {
            Some((_, known)) if operation == Write => *known = Write,
            Some(_) => {}
            None => operands.push((operand, operation)),
        }
    }
    operands
}

/// Read the operands one way: `permute` reads options after operands as GNU
/// does; otherwise options end at the first operand.
fn read_operands<'a>(
    head: &str,
    args: &[&'a str],
    permute: bool,
    unquote: &impl Fn(&str) -> String,
    is_link: &impl Fn(&str) -> bool,
) -> Vec<(Cow<'a, str>, AccessOperation)> {
    let mut args = args.iter().copied();
    let mut operands = Vec::new();
    let mut target_directory = None;
    let mut make_directories = false;
    // `cp -l` and `cp -s` make links to their sources, and every `ln` does.
    let mut links_sources = head == "ln";
    // These `cp` options copy a source that is a symbolic link as a link.
    let mut keeps_links = false;
    let mut options = true;
    let mut understood = true;
    while let Some(raw) = args.next() {
        let word = unquote(raw);
        if !options || word == "-" || !word.starts_with('-') {
            operands.push(Cow::Borrowed(raw));
            options &= permute;
        } else if word == "--" {
            options = false;
        } else if let Some(long) = word.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "target-directory" => {
                    target_directory = value.map_or_else(
                        || args.next().map(Cow::Borrowed),
                        |value| Some(attached(raw, "--target-directory=", value)),
                    );
                }
                // GNU requires a value for these; without `=` it is the next word.
                "group" | "mode" | "no-preserve" | "owner" | "sparse" | "strip-program"
                | "suffix" => {
                    if value.is_none() {
                        args.next();
                    }
                }
                "directory" if head == "install" => make_directories = true,
                "link" | "symbolic" => links_sources = true,
                "archive" | "no-dereference" | "recursive" => keeps_links = true,
                "backup"
                | "compare"
                | "copy-contents"
                | "debug"
                | "dereference"
                | "force"
                | "interactive"
                | "no-clobber"
                | "no-target-directory"
                | "one-file-system"
                | "parents"
                | "preserve"
                | "preserve-timestamps"
                | "reflink"
                | "relative"
                | "remove-destination"
                | "strip"
                | "update"
                | "verbose"
                | "exchange"
                | "no-copy"
                | "strip-trailing-slashes"
                | "context" => {}
                _ => understood = false,
            }
        } else {
            for (index, option) in word.char_indices().skip(1) {
                let end = index + option.len_utf8();
                match option {
                    't' => {
                        target_directory = if end == word.len() {
                            args.next().map(Cow::Borrowed)
                        } else {
                            Some(attached(raw, &word[..end], &word[end..]))
                        };
                        break;
                    }
                    'm' | 'o' | 'g' if head == "install" => {
                        if end == word.len() {
                            args.next();
                        }
                        break;
                    }
                    'S' if head != "install" => {
                        if end == word.len() {
                            args.next();
                        }
                        break;
                    }
                    'd' if head == "install" => make_directories = true,
                    'l' | 's' if head == "cp" => links_sources = true,
                    'a' | 'd' | 'P' | 'R' | 'r' if head == "cp" => keeps_links = true,
                    'a' | 'b' | 'c' | 'C' | 'd' | 'D' | 'f' | 'F' | 'h' | 'H' | 'i' | 'l' | 'L'
                    | 'n' | 'P' | 'p' | 'R' | 'r' | 's' | 'T' | 'u' | 'v' | 'x' | 'X' => {}
                    _ => understood = false,
                }
            }
        }
    }

    // Keep dynamic operands in position. Dropping an unresolved destination
    // would mistake a source for the destination and request the wrong grant.
    let destination = if make_directories {
        None
    } else if let Some(directory) = target_directory {
        Some(directory)
    } else if head == "ln" && operands.len() == 1 {
        // ln with one operand creates the new link in the working directory.
        Some(Cow::Borrowed("."))
    } else {
        operands.pop()
    };
    // A link to a source lets later writes through the link change the
    // source, so a linked source is written, not only read. Unknown options
    // can change the operand roles; only lower known sources to read.
    let source_operation = |operand: &str| {
        if head == "mv"
            || make_directories
            || !understood
            || links_sources
            || (keeps_links && is_link(operand))
        {
            Write
        } else {
            Read
        }
    };
    operands
        .into_iter()
        .map(|operand| {
            let operation = source_operation(&operand);
            (operand, operation)
        })
        .chain(destination.map(|path| (path, Write)))
        .collect()
}

fn attached<'a>(raw: &'a str, prefix: &str, value: &str) -> Cow<'a, str> {
    raw.strip_prefix(prefix)
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(super::indirect::quote(value)))
}

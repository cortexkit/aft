use std::borrow::Cow;

use crate::access_policy::AccessOperation::{self, Read, Write};

pub(super) const COMMANDS: &[&str] = &["cp", "mv", "install", "ln"];

pub(super) fn classify<'a>(
    head: &str,
    mut args: impl Iterator<Item = &'a str>,
    unquote: impl Fn(&str) -> String,
) -> Vec<(Cow<'a, str>, AccessOperation)> {
    let mut operands = Vec::new();
    let mut target_directory = None;
    let mut make_directories = false;
    let mut options = true;
    let mut understood = true;
    while let Some(raw) = args.next() {
        let word = unquote(raw);
        if !options || word == "-" || !word.starts_with('-') {
            operands.push(Cow::Borrowed(raw));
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
                "group" | "mode" | "owner" | "strip-program" | "suffix" => {
                    if value.is_none() {
                        args.next();
                    }
                }
                "directory" if head == "install" => make_directories = true,
                "archive"
                | "backup"
                | "compare"
                | "copy-contents"
                | "debug"
                | "dereference"
                | "force"
                | "interactive"
                | "link"
                | "no-clobber"
                | "no-dereference"
                | "no-target-directory"
                | "one-file-system"
                | "parents"
                | "preserve"
                | "no-preserve"
                | "preserve-timestamps"
                | "recursive"
                | "reflink"
                | "relative"
                | "remove-destination"
                | "sparse"
                | "strip"
                | "symbolic"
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
    // Unknown options can change the operand roles; only lower known sources to read.
    let source_operation = if head == "mv" || make_directories || !understood {
        Write
    } else {
        Read
    };
    operands
        .into_iter()
        .map(|operand| (operand, source_operation))
        .chain(destination.map(|path| (path, Write)))
        .collect()
}

fn attached<'a>(raw: &'a str, prefix: &str, value: &str) -> Cow<'a, str> {
    raw.strip_prefix(prefix)
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(super::indirect::quote(value)))
}

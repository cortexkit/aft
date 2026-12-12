//! What an awk program may write. Every awk (BWK awk on macOS, mawk and
//! gawk on Linux, gawk as `awk` in Git Bash) writes the file a `print` or
//! `printf` redirect names, runs a shell command for `system()` and for a
//! `|` pipe, and gawk edits its operands in place after
//! `-i inplace` or `@include "inplace"`. The scan doesn't follow what such
//! a program writes, so a program with a redirect, a pipe or `system()`,
//! one read from a file (`-f`, an `-i` library, an `@include`), one with a
//! shell expansion in its text, or a native extension (`-l`, `@load`)
//! makes the line's directory unknown, which asks for the exact command. A
//! program that only reads (`{print $1}`) asks nothing more.

use super::{literal_start, FolderWord};
use crate::bash_parse::decode_literal_word;

/// gawk's long options that take a value.
const LONG_VALUES: &[&str] = &[
    "include",
    "file",
    "source",
    "exec",
    "assign",
    "field-separator",
    "load",
];

/// gawk's long options that write the file named by their optional value,
/// which only comes attached (`--profile=FILE`). Without one, gawk writes a
/// default name in the working folder.
const LONG_OUTPUTS: &[&str] = &["dump-variables", "profile", "pretty-print"];

/// The file the long option `name=value` (without its dashes, any prefix of
/// the name) writes, when it is one of [`LONG_OUTPUTS`].
fn long_output(option: &str) -> Option<FolderWord> {
    let (name, value) = option.split_once('=')?;
    let writes = !name.is_empty()
        && !value.is_empty()
        && LONG_OUTPUTS.iter().any(|output| output.starts_with(name));
    writes.then(|| FolderWord::Raw(super::super::indirect::quote(value)))
}

/// What part of an awk program does to the files around it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    /// It only reads.
    Reads,
    /// It turns on gawk's in-place editing of the operands.
    InPlace,
    /// It may write files the scan can't name, or runs code the scan
    /// can't see.
    Unknown,
}

/// The files and folders `awk words…` (its words as written) writes, or
/// [`FolderWord::Unknown`] when its program may write anywhere.
pub(super) fn written_paths(words: &[&str]) -> Vec<FolderWord> {
    let mut effect = Effect::Reads;
    // The files gawk's dump, profile and pretty-print options name.
    let mut outputs = Vec::new();
    // Whether an option gave the program, so the first operand is a file.
    let mut program = false;
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        let Some(word) = decode_literal_word(raw) else {
            let start = literal_start(raw);
            // A tilde prefix expands to a folder, never to an option.
            if (start.is_empty() && !raw.starts_with('~')) || start.starts_with('-') {
                return vec![FolderWord::Unknown];
            }
            break;
        };
        if word == "-" || !word.starts_with('-') {
            break;
        }
        index += 1;
        if word == "--" {
            break;
        }
        // The value at `index`, as written, after the option word.
        let separate = |index: &mut usize| {
            *index += 1;
            words.get(*index - 1).copied()
        };
        if let Some(long) = word.strip_prefix("--") {
            if let Some(output) = long_output(long) {
                outputs.push(output);
                continue;
            }
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            let Some(option) = LONG_VALUES
                .iter()
                .find(|option| !name.is_empty() && option.starts_with(name))
            else {
                continue;
            };
            let value = match attached {
                Some(value) => Value::Text(value.to_owned()),
                None => Value::of(separate(&mut index)),
            };
            program |= matches!(*option, "file" | "source" | "exec");
            effect = effect.max(option_effect(option, &value));
            continue;
        }
        for (at, letter) in word[1..].char_indices() {
            let option = match letter {
                'e' => "source",
                'E' => "exec",
                'f' => "file",
                'i' => "include",
                'l' => "load",
                'v' | 'F' => "assign",
                // mawk's `-W exec FILE` and kin read a program from a file.
                'W' => "mawk",
                // gawk's optional values, attached: the rest of the word.
                // `-d`, `-p` and `-o` write the file it names.
                'd' | 'o' | 'p' => {
                    let rest = &word[1 + at + 1..];
                    if !rest.is_empty() {
                        outputs.push(FolderWord::Raw(super::super::indirect::quote(rest)));
                    }
                    break;
                }
                'D' | 'L' => break,
                _ => continue,
            };
            let rest = &word[1 + at + letter.len_utf8()..];
            let value = if rest.is_empty() {
                Value::of(separate(&mut index))
            } else {
                Value::Text(rest.to_owned())
            };
            // gawk reads `-W NAME=VALUE` as the long option `--NAME=VALUE`.
            if let ("mawk", Value::Text(text)) = (option, &value) {
                outputs.extend(long_output(text));
            }
            program |= matches!(letter, 'e' | 'E' | 'f');
            effect = effect.max(option_effect(option, &value));
            break;
        }
    }
    let operands = &words[index.min(words.len())..];
    let files = if program {
        operands
    } else {
        let Some((text, files)) = operands.split_first() else {
            outputs.extend(finish(effect, &[]));
            return outputs;
        };
        effect = effect.max(program_effect(&Value::of(Some(text))));
        files
    };
    outputs.extend(finish(effect, files));
    outputs
}

fn finish(effect: Effect, files: &[&str]) -> Vec<FolderWord> {
    match effect {
        Effect::Reads => Vec::new(),
        Effect::InPlace => files
            .iter()
            .map(|file| FolderWord::Raw((*file).to_owned()))
            .collect(),
        Effect::Unknown => vec![FolderWord::Unknown],
    }
}

/// An option's value: its text, or a word with an expansion.
enum Value {
    Text(String),
    Expanded,
    Missing,
}

impl Value {
    fn of(raw: Option<&str>) -> Self {
        match raw {
            None => Self::Missing,
            Some(raw) => match decode_literal_word(raw) {
                Some(text) => Self::Text(text),
                None => Self::Expanded,
            },
        }
    }
}

fn option_effect(option: &str, value: &Value) -> Effect {
    match option {
        "source" => program_effect(value),
        "include" => match value {
            Value::Text(text) if names_inplace(text) => Effect::InPlace,
            // Another library is a program the scan can't see.
            _ => Effect::Unknown,
        },
        "file" | "exec" | "load" => Effect::Unknown,
        "mawk" => match value {
            Value::Text(text) if !text.starts_with(['e', 'f', 's', 'i', 'l']) => Effect::Reads,
            _ => Effect::Unknown,
        },
        _ => Effect::Reads,
    }
}

/// Whether the include name `name` loads gawk's in-place extension,
/// spelled as a library name or a path to it.
fn names_inplace(name: &str) -> bool {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    matches!(last, "inplace" | "inplace.awk")
}

/// What the program text `value` does. A program with an expansion can't
/// be read: the expansion may add any token, such as a redirect.
fn program_effect(value: &Value) -> Effect {
    match value {
        Value::Text(text) => text_effect(text),
        Value::Expanded => Effect::Unknown,
        Value::Missing => Effect::Reads,
    }
}

/// Reads the awk program `text` token by token: strings, regular
/// expressions and comments are skipped, and a `/` starts a regular
/// expression only where an operand may start (otherwise it divides).
/// What the reading can't settle makes the program unknown rather than
/// guessed: a string or regular expression that doesn't end, a `"` inside
/// a regular expression (where a wrong guess about the `/` would start a
/// string that hides a redirect), or a bracket closed without its opener.
fn text_effect(text: &str) -> Effect {
    let effect = include_effect(text);
    if effect == Effect::Unknown {
        return effect;
    }
    let bytes = text.as_bytes();
    let mut at = 0;
    // The brackets open around the current token, each with whether it is
    // the parenthesis of an `if`, `while` or `for` header: a statement
    // follows that one, so a `/` after it starts a regular expression.
    let mut open: Vec<(u8, bool)> = Vec::new();
    // The depth a `print` or `printf` statement started at, while in one.
    let mut print: Option<usize> = None;
    let mut operand = true;
    // The previous token was `if`, `while` or `for`.
    let mut header = false;
    // The last byte that wasn't a blank or in a comment. After a comma, an
    // operator or an open bracket, awk reads a newline as a blank.
    let mut last = b';';
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        let next = bytes.get(at).copied();
        match byte {
            b' ' | b'\t' | b'\r' => continue,
            b'\\' if next == Some(b'\n') => {
                at += 1;
                continue;
            }
            // A comment leaves the statement where it was: after
            // `print "a", # c` the newline still continues it.
            b'#' => {
                while bytes.get(at).is_some_and(|byte| *byte != b'\n') {
                    at += 1;
                }
                continue;
            }
            _ => {}
        }
        let after_keyword = std::mem::take(&mut header);
        match byte {
            b'"' => {
                let Some(end) = skip_quoted(bytes, at) else {
                    return Effect::Unknown;
                };
                at = end;
                operand = false;
            }
            b'/' if operand => {
                let Some(end) = skip_regex(bytes, at) else {
                    return Effect::Unknown;
                };
                at = end;
                operand = false;
            }
            b'\n' if continues(last) => {}
            b'\n' | b';' | b'{' | b'}' => {
                print = None;
                operand = true;
            }
            b'(' | b'[' => {
                open.push((byte, byte == b'(' && after_keyword));
                operand = true;
            }
            b')' | b']' => {
                let opener = if byte == b')' { b'(' } else { b'[' };
                match open.pop() {
                    Some((found, header)) if found == opener => operand = header,
                    _ => return Effect::Unknown,
                }
            }
            // `||` is a logical or; any other `|` (and gawk's `|&`) pipes.
            b'|' if next == Some(b'|') => {
                at += 1;
                operand = true;
            }
            b'|' => return Effect::Unknown,
            // gawk's indirect call `@name(…)` calls the function whose name
            // the variable holds, built-ins such as `system` included.
            b'@' if indirect_call(&text[at..]) => return Effect::Unknown,
            // Inside `print`, an unbracketed `>` or `>>` is a redirect.
            b'>' if next != Some(b'=') && print == Some(open.len()) => return Effect::Unknown,
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = at - 1;
                while bytes
                    .get(at)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                {
                    at += 1;
                }
                let name = &text[start..at];
                if name == "system" && calls(&text[at..]) {
                    return Effect::Unknown;
                }
                if matches!(name, "print" | "printf") {
                    print = Some(open.len());
                }
                header = matches!(name, "if" | "while" | "for");
                // After a keyword an operand may follow; after a name or
                // a number, `/` divides. `getline` alone is a complete
                // operand, so `getline / 1` divides.
                operand = matches!(
                    name,
                    "print" | "printf" | "return" | "in" | "case" | "else" | "do"
                );
            }
            byte if byte.is_ascii_digit() || byte == b'.' => {
                while bytes
                    .get(at)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'.')
                {
                    at += 1;
                }
                operand = false;
            }
            // A postfix `++` or `--` ends an operand, so a `/` after it
            // divides.
            b'+' | b'-' if next == Some(byte) && !operand => at += 1,
            // `$`, operators and `,` come before an operand.
            _ => operand = true,
        }
        last = byte;
    }
    effect
}

/// Whether a newline after the byte `last` continues the statement.
fn continues(last: u8) -> bool {
    matches!(
        last,
        b',' | b'('
            | b'['
            | b'&'
            | b'|'
            | b'+'
            | b'-'
            | b'*'
            | b'%'
            | b'='
            | b'<'
            | b'>'
            | b'!'
            | b'?'
            | b':'
            | b'~'
            | b'^'
    )
}

/// Whether `rest`, the text after an `@`, is a variable name (gawk allows
/// a `namespace::` prefix) followed by a call's `(`.
fn indirect_call(rest: &str) -> bool {
    let name = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == ':'))
        .unwrap_or(rest.len());
    name > 0 && calls(&rest[name..])
}

/// Whether `rest`, the text after a name, opens a call: blanks and
/// backslash-newlines may come before the `(`.
fn calls(mut rest: &str) -> bool {
    loop {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        match trimmed.strip_prefix("\\\n") {
            Some(after) => rest = after,
            None => return trimmed.starts_with('('),
        }
    }
}

/// gawk's `@include "FILE"` and `@load "EXT"` directives: the in-place
/// library turns on in-place editing, anything else is code the scan can't
/// see.
fn include_effect(text: &str) -> Effect {
    let mut effect = Effect::Reads;
    for (at, _) in text.match_indices('@') {
        let rest = &text[at + 1..];
        if rest.starts_with("load") {
            return Effect::Unknown;
        }
        let Some(directive) = rest.strip_prefix("include") else {
            continue;
        };
        let name = directive
            .trim_start_matches([' ', '\t'])
            .strip_prefix('"')
            .and_then(|name| name.split_once('"'))
            .map(|(name, _)| name);
        match name {
            Some(name) if names_inplace(name) => effect = effect.max(Effect::InPlace),
            _ => return Effect::Unknown,
        }
    }
    effect
}

/// The index just after the string that starts before `at`, skipping
/// escaped characters, or `None` when the string doesn't end on its line.
fn skip_quoted(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let byte = *bytes.get(at)?;
        at += 1;
        match byte {
            b'\\' => {
                bytes.get(at)?;
                at += 1;
            }
            b'"' => return Some(at),
            b'\n' => return None,
            _ => {}
        }
    }
}

/// The index just after the regular expression that starts before `at`,
/// skipping escapes and bracket expressions, where `/` needn't be escaped.
/// `None` when it doesn't end on its line or holds a `"`.
fn skip_regex(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let byte = *bytes.get(at)?;
        at += 1;
        match byte {
            b'\\' => {
                bytes.get(at)?;
                at += 1;
            }
            b'[' => at = skip_bracket(bytes, at)?,
            b'/' => return Some(at),
            b'\n' | b'"' => return None,
            _ => {}
        }
    }
}

/// The index just after the bracket expression whose `[` is before `at`,
/// read as POSIX reads one: a `]` first in the list (after `[` or `[^`) is
/// literal, and `[:alpha:]`, `[.a.]` and `[=a=]` inside it don't close it.
/// `None` when it doesn't close on its line or holds a `"`.
fn skip_bracket(bytes: &[u8], mut at: usize) -> Option<usize> {
    if bytes.get(at) == Some(&b'^') {
        at += 1;
    }
    if bytes.get(at) == Some(&b']') {
        at += 1;
    }
    loop {
        let byte = *bytes.get(at)?;
        at += 1;
        match byte {
            b']' => return Some(at),
            b'[' if matches!(bytes.get(at), Some(b':' | b'.' | b'=')) => {
                let kind = bytes[at];
                at += 1;
                loop {
                    let byte = *bytes.get(at)?;
                    at += 1;
                    if byte == kind && bytes.get(at) == Some(&b']') {
                        at += 1;
                        break;
                    }
                    if matches!(byte, b'\n' | b'"') {
                        return None;
                    }
                }
            }
            b'\\' => {
                bytes.get(at)?;
                at += 1;
            }
            b'\n' | b'"' => return None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{text_effect, Effect};

    #[test]
    fn awk_program_text_is_read_token_by_token() {
        let unknown = [
            "{print > \"/usr/x\"}",
            "{print >> \"x\"}",
            "{printf \"%s\", $1 > \"x\"}",
            "{printf(\"%s\", $1) > \"x\"}",
            "{print | \"cat > x\"}",
            "{print |& \"cmd\"}",
            "BEGIN{\"date\" | getline d}",
            "BEGIN{system(\"rm x\")}",
            "BEGIN { system (\"rm x\") }",
            "@load \"filefuncs\"",
            "@include \"lib.awk\"",
            "{print $1 > out}",
            "NR > 1 {print > $2}",
            "{printf \"%s\",\n $1 > \"x\"}",
            "{x = n++ / 2; system(\"rm x\") } # /",
            "BEGIN { system \\\n(\"rm x\") }",
        ];
        for text in unknown {
            assert!(text_effect(text) == Effect::Unknown, "{text}");
        }
        let reads = [
            "{print $1}",
            "$1 > 5 {print}",
            "{print ($1 > 5)}",
            "{print a[$1 > 2]}",
            "{print $1 >= 2}",
            "/a|b/ {print}",
            "{print \"a|b>c\"}",
            "{x = $1 / 2; print x}",
            "$1 || $2 {print}",
            "{print} # | > system(",
            "{n = split($0, a, /[|]/)}",
            "{ mysystem = 1 }",
        ];
        for text in reads {
            assert!(text_effect(text) == Effect::Reads, "{text}");
        }
        assert!(text_effect("@include \"inplace\"; {sub(/a/, \"b\")} 1") == Effect::InPlace);
    }
}

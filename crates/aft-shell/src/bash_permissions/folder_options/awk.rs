//! What an awk program may write. Every awk (BWK awk on macOS, mawk and
//! gawk on Linux, gawk as `awk` in Git Bash) writes the file a `print` or
//! `printf` redirect names, runs a shell command for `system()` and for a
//! `|` pipe, and gawk edits its operands in place after
//! `-i inplace` or `@include "inplace"`. The scan doesn't follow what such
//! a program writes, so a program with a redirect, a pipe or `system()`,
//! one read from a file (`-f`, an `-i` library, an `@include`), one with a
//! shell expansion in its text, one with gawk's indirect call (`@f(…)`), or
//! a native extension (`-l`, `@load`) makes the line's directory unknown,
//! which asks for the exact command. gawk's `-d`, `-p` and `-o` (and their
//! long forms) write the file their attached value names. A program that
//! only reads (`{print $1}`) asks nothing more.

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

/// In-place editing names write targets even when another effect is unknown.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Effect {
    in_place: bool,
    unknown: bool,
}

impl Effect {
    const READS: Self = Self {
        in_place: false,
        unknown: false,
    };
    const IN_PLACE: Self = Self {
        in_place: true,
        ..Self::READS
    };
    const UNKNOWN: Self = Self {
        unknown: true,
        ..Self::READS
    };

    fn combine(self, other: Self) -> Self {
        Self {
            in_place: self.in_place || other.in_place,
            unknown: self.unknown || other.unknown,
        }
    }
}

/// The files and folders `awk words…` (its words as written) writes, with
/// [`FolderWord::Unknown`] alongside them when the scan can't see everything:
/// a program that may write anywhere, or an option word it can't read.
pub(super) fn written_paths(words: &[&str]) -> Vec<FolderWord> {
    let mut effect = Effect::READS;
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
                // This word may be an option the scan can't read; the output
                // options before it still name files gawk writes, so keep them
                // alongside the exact-command ask.
                let mut out = vec![FolderWord::Unknown];
                out.extend(outputs);
                return out;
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
            effect = effect.combine(option_effect(option, &value));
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
            effect = effect.combine(option_effect(option, &value));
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
        effect = effect.combine(program_effect(&Value::of(Some(text))));
        files
    };
    outputs.extend(finish(effect, files));
    outputs
}

fn finish(effect: Effect, files: &[&str]) -> Vec<FolderWord> {
    let mut outputs = Vec::new();
    if effect.unknown {
        outputs.push(FolderWord::Unknown);
    }
    if effect.in_place {
        outputs.extend(files.iter().map(|file| FolderWord::Raw((*file).to_owned())));
    }
    outputs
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
            Value::Text(text) if names_inplace(text) => Effect::IN_PLACE,
            // Another library is a program the scan can't see.
            _ => Effect::UNKNOWN,
        },
        "file" | "exec" | "load" => Effect::UNKNOWN,
        "mawk" => match value {
            Value::Text(text) if !text.starts_with(['e', 'f', 's', 'i', 'l']) => Effect::READS,
            _ => Effect::UNKNOWN,
        },
        _ => Effect::READS,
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
        Value::Expanded => Effect::UNKNOWN,
        Value::Missing => Effect::READS,
    }
}

/// Reads the awk program `text` token by token: strings, regular
/// expressions and comments are skipped, and a `/` starts a regular
/// expression only where an operand may start (otherwise it divides).
/// What the reading can't settle makes the program unknown rather than
/// guessed: a string, regular expression or bracket expression that doesn't
/// end, a `"` inside a regular expression (where a wrong guess about the
/// `/` would start a string that hides a redirect), a bracket closed
/// without its opener, or an `@` that isn't a typed regular expression or
/// a directive.
fn text_effect(text: &str) -> Effect {
    let mut effect = Effect::READS;
    let bytes = text.as_bytes();
    let mut at = 0;
    // The brackets open around the current token, each with whether it is
    // the parenthesis of an `if`, `while` or `for` header. awk reads a
    // statement after that one, so the scan reads a `/` right after it as
    // the start of a regular expression.
    let mut open: Vec<(u8, bool)> = Vec::new();
    // The depth a `print` or `printf` statement started at, while in one.
    let mut print: Option<usize> = None;
    let mut operand = true;
    // Whether the previous token was `if`, `while` or `for`; the next
    // token clears it, and marks its header when it is a `(`.
    let mut header = false;
    // The current token starts a statement, where gawk reads `@include`,
    // `@load` and `@namespace`.
    let mut start = true;
    // The first byte of the last token (outside blanks and comments). After
    // a comma, an operator or an open bracket, awk reads a newline as a
    // blank.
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
        let at_start = std::mem::take(&mut start);
        match byte {
            b'"' => {
                let Some(end) = skip_quoted(bytes, at) else {
                    return effect.combine(Effect::UNKNOWN);
                };
                at = end;
                operand = false;
            }
            b'/' if operand => {
                let Some(end) = skip_regex(bytes, at) else {
                    return effect.combine(Effect::UNKNOWN);
                };
                at = end;
                operand = false;
            }
            b'\n' if continues(last) => start = at_start,
            b'\n' | b';' | b'{' | b'}' => {
                print = None;
                operand = true;
                start = true;
            }
            b'(' | b'[' => {
                open.push((byte, byte == b'(' && after_keyword));
                operand = true;
            }
            b')' | b']' => {
                let opener = if byte == b')' { b'(' } else { b'[' };
                match open.pop() {
                    Some((found, header)) if found == opener => operand = header,
                    _ => return effect.combine(Effect::UNKNOWN),
                }
            }
            // `||` is a logical or; any other `|` (and gawk's `|&`) pipes.
            b'|' if next == Some(b'|') => {
                at += 1;
                operand = true;
            }
            b'|' => {
                effect.unknown = true;
                operand = true;
            }
            // gawk's typed regular expression `@/…/`.
            b'@' if next == Some(b'/') => operand = true,
            // Any other `@` is gawk's indirect call `@name(…)`, which calls
            // the function a variable names, built-ins such as `system`
            // included (or a syntax error in the other awks).
            b'@' => {
                let directive = at_start.then(|| directive_effect(&text[at..])).flatten();
                effect = effect.combine(directive.unwrap_or(Effect::UNKNOWN));
                operand = true;
            }
            // Inside `print`, an unbracketed `>` or `>>` is a redirect. Only
            // `"/dev/stderr"` and `"/dev/stdout"` as the whole target write
            // the awk's own output; an input redirect on those descriptors
            // counts as written through the alias (see `descriptor_aliases`).
            b'>' if next != Some(b'=') && print == Some(open.len()) => {
                if let Some(end) = own_output(bytes, at) {
                    at = end;
                    operand = false;
                    last = b'"';
                    continue;
                }
                effect.unknown = true;
                operand = true;
            }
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
                    effect.unknown = true;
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

/// What the gawk directive in `rest` (the text after an `@` that starts a
/// statement) does, or `None` when `rest` names no directive:
/// `@include "inplace"` turns on in-place editing, any other `@include` or
/// `@load` is code the scan can't see, and `@namespace` only reads.
fn directive_effect(rest: &str) -> Option<Effect> {
    let end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(rest.len());
    let effect = match &rest[..end] {
        "namespace" => Effect::READS,
        "load" => Effect::UNKNOWN,
        "include" => {
            let name = rest[end..]
                .trim_start_matches([' ', '\t'])
                .strip_prefix('"')
                .and_then(|name| name.split_once('"'))
                .map(|(name, _)| name);
            match name {
                Some(name) if names_inplace(name) => Effect::IN_PLACE,
                _ => Effect::UNKNOWN,
            }
        }
        _ => return None,
    };
    Some(effect)
}

/// The index just after the target of the `print` redirect whose `>` is
/// before `at`, when that target is only `"/dev/stderr"` or
/// `"/dev/stdout"`, the awk's own output; `None` for any other target.
fn own_output(bytes: &[u8], mut at: usize) -> Option<usize> {
    if bytes.get(at) == Some(&b'>') {
        at += 1;
    }
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    let start = at;
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let end = skip_quoted(bytes, start + 1)?;
    if !matches!(&bytes[start..end], b"\"/dev/stderr\"" | b"\"/dev/stdout\"") {
        return None;
    }
    // Anything after the string but the statement's end (`"/dev/stderr" x`)
    // would join it to the name.
    let mut after = end;
    while matches!(bytes.get(after), Some(b' ' | b'\t' | b'\r')) {
        after += 1;
    }
    matches!(bytes.get(after), None | Some(b';' | b'}' | b'\n' | b'#')).then_some(end)
}

/// The index just after the string that starts before `at`, skipping
/// escaped characters (a backslash-newline included), or `None` when the
/// string reaches an unescaped newline or the end of the text first.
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
/// `None` when it, or a bracket expression in it, reaches an unescaped
/// newline or the end of the text first, or holds a `"`.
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
/// `None` when it reaches an unescaped newline or the end of the text
/// before it closes, or holds a `"`.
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
            assert!(text_effect(text) == Effect::UNKNOWN, "{text}");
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
            assert!(text_effect(text) == Effect::READS, "{text}");
        }
        assert!(text_effect("@include \"inplace\"; {sub(/a/, \"b\")} 1") == Effect::IN_PLACE);
        let both = Effect::IN_PLACE.combine(Effect::UNKNOWN);
        assert!(text_effect("@include \"library\"\n@include \"inplace\"\n{print}") == both);
        assert!(text_effect("{print > \"out\"}\n@include \"inplace\"") == both);
    }
}

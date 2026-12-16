//! The access a command line needs to a working directory outside the project.

mod reader_options;

use std::path::Path;
use tree_sitter::Node;

use super::executable_case::{program_name, ExecutableNames};
use super::indirect_word::scalar_word;
use crate::access_policy::AccessOperation;
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};
use reader_options::Options;

#[cfg(unix)]
pub(super) fn known_reader_long_option(program: &str, name: &str) -> bool {
    reader_options::for_program(program).is_some_and(|options| {
        [
            options.long_flags,
            options.long_valued,
            options.long_optional,
        ]
        .into_iter()
        .any(|names| names.contains(&name))
    })
}

/// The access a line needs to each outside folder it works in: its starting
/// folder and every `cd`, `pushd` or `popd` destination.
///
/// Many programs write in their working folder through relative paths, or by
/// what they are (`git clean`, `make`, `sed -i`, `tar x`), and name no path the
/// scanner can see. So the folder counts as written unless every command in
/// the line is a known reader and no redirect can write relative to it. The
/// whole line is checked rather than only the commands after a directory
/// change, because loops, functions, failed `cd`s and `||` branches can run
/// any command in any of the line's folders.
///
/// `commands` holds each command node, its program word as the readability
/// check decoded it (`None` when it could not), and the words a heredoc
/// opener moved after the command.
pub(super) fn operation<'a, 'tree: 'a>(
    root: Node<'tree>,
    source: &str,
    commands: impl IntoIterator<Item = (Node<'tree>, Option<&'a str>, &'a [Node<'tree>])>,
    names: ExecutableNames,
) -> AccessOperation {
    let only_reads = !may_write_in_cwd(root, source)
        && commands.into_iter().all(|(command, decoded, extra)| {
            let Some(name) = command.child_by_field_name("name") else {
                return false;
            };
            // The program word must be spelled plainly, as the shell passes
            // it: quotes, escapes and expansions (`\cat`, `ca\t`, `${x}cat`)
            // are not read as a reader's name.
            let raw = text(source, name);
            if decoded != Some(raw) || !plain_program(raw) {
                return false;
            }
            let program = program_name(raw, names);
            match program.as_ref() {
                "cd" | "pushd" | "popd" => true,
                _ => reads_command(command, source, extra, &program).unwrap_or(false),
            }
        });
    if only_reads {
        AccessOperation::Read
    } else {
        AccessOperation::Write
    }
}

fn may_write_in_cwd(node: Node<'_>, source: &str) -> bool {
    // Assignments and definitions can change which program a later word runs.
    if matches!(
        node.kind(),
        "variable_assignment" | "declaration_command" | "unset_command" | "function_definition"
    ) {
        return true;
    }
    // A redirect need not belong to a command. An output path that isn't a
    // known absolute path may be opened in any of the line's working folders.
    // So may one through `/proc/self/cwd` or a kin of it, which leads to the
    // shell's own folder however it is spelled.
    if node.kind() == "file_redirect"
        && super::scan::writes_file(source, node)
        && !node
            .child_by_field_name("destination")
            .and_then(|target| decode_literal_word(text(source, target)))
            .is_some_and(|target| {
                let target = Path::new(&target);
                target.is_absolute() && !super::path_resolution::reaches_own_process(target)
            })
    {
        return true;
    }
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| may_write_in_cwd(child, source));
    found
}

/// A program name with no quoting, escaping, expansion or folder: `./cat`
/// or `bin/ls` runs a file from the folder itself.
fn plain_program(raw: &str) -> bool {
    raw == "["
        || (!raw.is_empty()
            && raw.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+')
            }))
}

/// Whether a modeled reader only reads with these arguments. Callers must
/// first establish that the written command actually runs `program`.
pub(super) fn reads_command<'tree>(
    command: Node<'tree>,
    source: &str,
    extra: &[Node<'tree>],
    program: &str,
) -> Option<bool> {
    // Repository configuration can run programs even for Git's nominal
    // readers, such as diff and status (fsmonitor, textconv, an external
    // diff), and those programs may write or change names.
    if program == "git" {
        return Some(false);
    }
    let options = reader_options::for_program(program);
    if options.is_none() && !matches!(program, "echo" | "true" | "false") {
        return None;
    }
    let Some(mut words) = super::redirect_args::arguments(command, source) else {
        return Some(false);
    };
    words.extend_from_slice(extra);
    let reads = match program {
        // These print or ignore every argument: no spelling of one can write,
        // change a variable or run anything.
        "echo" | "true" | "false" => true,
        "sed" => options
            .and_then(|options| parse(source, &words, &options))
            .is_some_and(|parsed| sed_reads_only(&parsed)),
        _ => options.is_some_and(|options| parse(source, &words, &options).is_some()),
    };
    Some(reads)
}

/// Explicit roots of the recursive readers, not the ordinary working directory.
pub(super) fn recursive_read_paths<'s>(
    command: Node<'_>,
    source: &'s str,
    extra: &[Node<'_>],
    program: &str,
) -> Option<Vec<&'s str>> {
    if !matches!(program, "du" | "grep" | "egrep" | "fgrep" | "ls") {
        return None;
    }
    let options = reader_options::for_program(program)?;
    let mut words = super::redirect_args::arguments(command, source)?;
    words.extend_from_slice(extra);
    let parsed = parse(source, &words, &options)?;
    let is_grep = matches!(program, "grep" | "egrep" | "fgrep");
    let recursive = program == "du"
        || parsed.recursive
        || (is_grep
            && (parsed.lower_r
                || parsed.values.iter().any(|(option, value)| {
                    matches!(*option, "d" | "directories")
                        && decode_literal_word(value).as_deref() == Some("recurse")
                })));
    if !recursive {
        return None;
    }
    let has_pattern_option = parsed
        .values
        .iter()
        .any(|(option, _)| matches!(*option, "e" | "regexp" | "f" | "file"));
    if is_grep && !has_pattern_option && parsed.operands.is_empty() {
        return None;
    }
    Some(
        parsed
            .operands
            .into_iter()
            .skip(usize::from(is_grep && !has_pattern_option))
            .collect(),
    )
}

/// `sed` without a script that can write (`w`, `W`) or run a command (`e`).
/// Any script holding one of those letters anywhere counts, which also
/// refuses some harmless text. A script whose text is not fixed (`"$s"`)
/// counts as well.
fn sed_reads_only(parsed: &Parsed<'_>) -> bool {
    let mut scripts: Vec<&str> = parsed
        .values
        .iter()
        .filter(|(option, _)| matches!(*option, "e" | "expression"))
        .map(|(_, value)| *value)
        .collect();
    if scripts.is_empty() {
        match parsed.operands.first() {
            Some(script) => scripts.push(script),
            None => return false,
        }
    }
    scripts.iter().all(|script| {
        decode_literal_word(script).is_some_and(|script| !script.contains(['w', 'W', 'e']))
    })
}

/// A reader's words split into option values and operands, as written.
#[derive(Default)]
struct Parsed<'s> {
    values: Vec<(&'s str, &'s str)>,
    operands: Vec<&'s str>,
    recursive: bool,
    lower_r: bool,
}

/// Read the words the way GNU tools do, with options anywhere before `--`;
/// BSD tools read fewer words as options, so every word they read as one is
/// checked here too. `None` when a word is, or may be, an option that is not
/// on the reader's list, or an option is not spelled plainly.
///
/// An option's own spelling (`-n`, `--lines`) must be plain letters, digits
/// and dashes: a quote, escape or expansion in it is read differently by the
/// shell than here (`--outpu\t`, `-'o'`, `${x}-o`). A value may be quoted.
fn parse<'s>(source: &'s str, words: &[Node<'_>], options: &Options) -> Option<Parsed<'s>> {
    let mut parsed = Parsed::default();
    let mut words = words.iter().copied();
    while let Some(word) = words.next() {
        let raw = text(source, word);
        if raw == "-" {
            // Standard input.
            parsed.operands.push(raw);
            continue;
        }
        if !raw.starts_with('-') {
            if !operand(source, word) {
                return None;
            }
            parsed.operands.push(raw);
            continue;
        }
        if raw == "--" && options.double_dash {
            // Every later word is an operand, however it expands.
            parsed.operands.extend(words.map(|word| text(source, word)));
            break;
        }
        if let Some(long) = raw.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if !plain_option(name) || (value.is_some() && !keeps_prefix(source, word)) {
                return None;
            }
            if options.long_optional.contains(&name)
                || (value.is_none() && options.long_flags.contains(&name))
            {
                parsed.recursive |= matches!(name, "recursive" | "dereference-recursive");
                continue;
            }
            if !options.long_valued.contains(&name) {
                return None;
            }
            let value = match value {
                Some(value) => value,
                None => next_value(source, &mut words)?,
            };
            parsed.values.push((name, value));
            continue;
        }
        if options.words.contains(&raw) {
            continue;
        }
        if options.valued_words.contains(&raw) {
            next_value(source, &mut words)?;
            continue;
        }
        if !options.words.is_empty() || !options.valued_words.is_empty() {
            return None;
        }
        let letters = &raw[1..];
        for (index, letter) in letters.char_indices() {
            if !letter.is_ascii_alphanumeric() {
                return None;
            }
            if options.flags.contains(letter) {
                parsed.recursive |= letter == 'R';
                parsed.lower_r |= letter == 'r';
                continue;
            }
            let takes_next = options.valued.contains(letter);
            if !takes_next && !options.attached.contains(letter) {
                return None;
            }
            let rest = &letters[index + 1..];
            let name = &letters[index..index + 1];
            if !rest.is_empty() {
                if !keeps_prefix(source, word) {
                    return None;
                }
                parsed.values.push((name, rest));
            } else if takes_next {
                parsed.values.push((name, next_value(source, &mut words)?));
            }
            break;
        }
    }
    Some(parsed)
}

/// The next word as an option's value. It may start with a dash, but must
/// stay one word, or start with a fixed character other than a dash.
fn next_value<'tree, 's>(
    source: &'s str,
    words: &mut impl Iterator<Item = Node<'tree>>,
) -> Option<&'s str> {
    let word = words.next()?;
    (scalar_word(source, word) || operand(source, word)).then(|| text(source, word))
}

fn plain_option(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Whether every word the shell makes of this one starts with a fixed
/// character other than a dash, so that none of them is read as an option.
fn operand(source: &str, word: Node<'_>) -> bool {
    // A process substitution becomes a `/dev/fd/N` path. Without an
    // expansion anywhere in it, nothing after it can split the word either.
    if word.kind() == "process_substitution"
        || (word.kind() == "concatenation"
            && word
                .named_child(0)
                .is_some_and(|first| first.kind() == "process_substitution")
            && !text(source, word).contains(['$', '`']))
    {
        return true;
    }
    let raw = text(source, word);
    // An empty word (`''`) is an operand, never an option.
    if decode_literal_word(raw).is_some_and(|value| value.is_empty()) {
        return true;
    }
    // A leading `~` becomes a folder path (or stays `~`).
    if raw.starts_with('~') {
        return scalar_word(source, word);
    }
    decode_literal_prefix(raw)
        .chars()
        .next()
        .is_some_and(|first| first != '-')
        && keeps_prefix(source, word)
}

/// Whether the word has no expansion that can split it into several words.
/// Globs and brace expansions may make several words, but each keeps the
/// text in front of them.
fn keeps_prefix(source: &str, word: Node<'_>) -> bool {
    match word.kind() {
        "word" | "number" | "raw_string" | "ansi_c_string" | "brace_expression" => true,
        "string" | "translated_string" => scalar_word(source, word),
        "concatenation" => {
            let mut cursor = word.walk();
            let mut end = word.start_byte();
            for child in word.named_children(&mut cursor) {
                if child.start_byte() != end || !keeps_prefix(source, child) {
                    return false;
                }
                end = child.end_byte();
            }
            end == word.end_byte()
        }
        _ => false,
    }
}

fn text<'s>(source: &'s str, node: Node<'_>) -> &'s str {
    node.utf8_text(source.as_bytes()).unwrap_or_default()
}

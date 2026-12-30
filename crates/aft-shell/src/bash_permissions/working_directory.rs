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
pub(super) fn plain_program(raw: &str) -> bool {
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
    let args = written_args(source, &words);
    let reads = match program {
        // These print or ignore every argument: no spelling of one can write,
        // change a variable or run anything.
        "echo" | "true" | "false" => true,
        "sed" => options
            .and_then(|options| parse(&args, &options, false))
            .is_some_and(|parsed| sed_reads_only(&parsed)),
        _ => options.is_some_and(|options| parse(&args, &options, false).is_some()),
    };
    Some(reads)
}

/// The trees a recursive reader walks.
pub(super) struct TreeReads {
    /// The words naming them, as written; none when it walks its working
    /// folder.
    pub roots: Vec<String>,
    /// Whether it also follows the links it finds inside them (`grep -R`,
    /// `du -L`, `ls -RL`). Links named by the words themselves are followed
    /// by the scan when it places each word.
    pub follows_links: bool,
}

/// File operands that are read without an ask: listing names and testing a
/// file's properties. Options and string tests do not name a file.
pub(super) fn report_read_operands<'tree>(
    command: Node<'tree>,
    source: &str,
    extra: &[Node<'tree>],
    program: &str,
    words: &[&str],
    bases: &[Option<&Path>],
) {
    let report = |operands: &[&str]| {
        for cwd in bases {
            super::scan_report::note_read_operands(operands.iter().copied(), *cwd);
        }
    };
    match program {
        "ls" | "head" | "tail" | "wc" | "du" | "grep" | "egrep" | "fgrep" => {
            let Some(options) = reader_options::for_program(program) else {
                return;
            };
            let Some(mut well_formed) = super::redirect_args::arguments(command, source) else {
                return;
            };
            well_formed.extend_from_slice(extra);
            let args = written_args(source, &well_formed);
            let grep = matches!(program, "grep" | "egrep" | "fgrep");
            for gnu in [false, true] {
                if let Some(parsed) = parse(&args, &options, gnu) {
                    let has_pattern_option = parsed
                        .values
                        .iter()
                        .any(|(option, _)| matches!(*option, "e" | "regexp" | "f" | "file"));
                    let skip = usize::from(grep && !has_pattern_option);
                    report(parsed.operands.get(skip..).unwrap_or_default());
                    for (option, value) in parsed.values {
                        if (grep && matches!(option, "f" | "file" | "exclude-from"))
                            || matches!(option, "files0-from")
                        {
                            report(&[value]);
                        }
                    }
                }
            }
        }
        "test" | "[" => {
            let operands = if program == "[" {
                let Some(operands) = words.strip_suffix(&["]"]) else {
                    return;
                };
                operands
            } else {
                words
            };
            if let [op, path] | ["!", op, path] = operands {
                if matches!(
                    *op,
                    "-a" | "-b"
                        | "-c"
                        | "-d"
                        | "-e"
                        | "-f"
                        | "-g"
                        | "-G"
                        | "-h"
                        | "-k"
                        | "-L"
                        | "-N"
                        | "-O"
                        | "-p"
                        | "-r"
                        | "-s"
                        | "-S"
                        | "-u"
                        | "-w"
                        | "-x"
                ) {
                    report(&[*path]);
                }
            }
        }
        _ => {}
    }
}

/// The trees `du`, `grep` or `ls` read with these words: `Ok(None)` when
/// they read none, or the program is another one, and `Err(())` when the
/// scan can't tell, so the caller must not treat the command as reading no
/// tree. A quoted or escaped option (`'-r'`, `-\R`) is the option the
/// program gets once the shell removes the quoting, so the words are read
/// again after quote removal when they don't parse as written. GNU reads a
/// value after some letters that BSD reads as flags (`ls -R -w 80`), so the
/// trees of both readings count.
pub(super) fn recursive_reads(
    command: Node<'_>,
    source: &str,
    extra: &[Node<'_>],
    program: &str,
) -> Result<Option<TreeReads>, ()> {
    if !matches!(program, "du" | "grep" | "egrep" | "fgrep" | "ls") {
        return Ok(None);
    }
    let options = reader_options::for_program(program).ok_or(())?;
    let mut words = super::redirect_args::arguments(command, source).ok_or(())?;
    words.extend_from_slice(extra);
    let written = written_args(source, &words);
    let decoded: Option<Vec<String>> = written
        .iter()
        .map(|arg| decode_literal_word(arg.raw))
        .collect();
    // A word with an expansion may be any option, so only fully literal
    // words can be read again.
    let literal: Option<Vec<Arg<'_>>> = decoded.as_ref().map(|decoded| {
        written
            .iter()
            .zip(decoded)
            .map(|(arg, text)| Arg::literal(arg.raw, text))
            .collect()
    });
    let mut reads: Option<TreeReads> = None;
    for gnu in [false, true] {
        if gnu && options.gnu_valued.is_empty() {
            continue;
        }
        let (parsed, unquoted) = match parse(&written, &options, gnu) {
            Some(parsed) => (parsed, false),
            None => (
                parse(literal.as_deref().ok_or(())?, &options, gnu).ok_or(())?,
                true,
            ),
        };
        let Some(mut next) = tree_reads(program, parsed, unquoted)? else {
            continue;
        };
        reads = Some(match reads {
            None => next,
            Some(mut reads) => {
                // An empty list means the working folder; spell it out so
                // the other reading's folders don't replace it.
                for roots in [&mut reads.roots, &mut next.roots] {
                    if roots.is_empty() {
                        roots.push(".".to_owned());
                    }
                }
                for root in next.roots {
                    if !reads.roots.contains(&root) {
                        reads.roots.push(root);
                    }
                }
                reads.follows_links |= next.follows_links;
                reads
            }
        });
    }
    Ok(reads)
}

/// The trees one reading of a reader's words walks. `unquoted`: the option
/// values are already the text the program gets.
fn tree_reads(program: &str, parsed: Parsed<'_>, unquoted: bool) -> Result<Option<TreeReads>, ()> {
    let is_grep = matches!(program, "grep" | "egrep" | "fgrep");
    // `grep -d recurse` (`--directories`) walks the folders it is given. A
    // value the scan can't read (`-d "$MODE"`) may be `recurse` as well.
    let mut recurse_value = Some(false);
    for (option, value) in &parsed.values {
        if is_grep && matches!(*option, "d" | "directories") {
            let value = if unquoted {
                Some((*value).to_owned())
            } else {
                decode_literal_word(value)
            };
            recurse_value = match (recurse_value, value) {
                (Some(found), Some(value)) => Some(found || value == "recurse"),
                _ => None,
            };
        }
    }
    let recursive = program == "du"
        || parsed.recursive
        || (is_grep && (parsed.lower_r || recurse_value.ok_or(())?));
    if !recursive {
        return Ok(None);
    }
    // `du --files0-from=F` reads the folders F names.
    if parsed
        .values
        .iter()
        .any(|(option, _)| *option == "files0-from")
    {
        return Err(());
    }
    // GNU `grep -R` follows every link it meets; BSD grep does with `-S`.
    let follows_links = if is_grep {
        parsed.letters.contains(['R', 'S']) || parsed.long_flags.contains(&"dereference-recursive")
    } else {
        parsed.letters.contains('L') || parsed.long_flags.contains(&"dereference")
    };
    let has_pattern_option = parsed
        .values
        .iter()
        .any(|(option, _)| matches!(*option, "e" | "regexp" | "f" | "file"));
    if is_grep && !has_pattern_option && parsed.operands.is_empty() {
        return Ok(None);
    }
    let roots = parsed
        .operands
        .into_iter()
        .skip(usize::from(is_grep && !has_pattern_option))
        .map(str::to_owned)
        .collect();
    Ok(Some(TreeReads {
        roots,
        follows_links,
    }))
}

/// Interpret an executed grep's argv using the same BSD/GNU reader rules as
/// the permission scan. The returned indexes select the original byte words.
#[cfg(any(target_os = "macos", all(unix, test)))]
pub(super) fn grep_argv_starts(program: &str, args: &[&[u8]]) -> Option<(bool, Vec<usize>)> {
    let options = reader_options::for_program(program)?;
    let texts: Vec<_> = args
        .iter()
        .map(|arg| String::from_utf8_lossy(arg))
        .collect();
    let words: Vec<_> = texts.iter().map(|text| Arg::literal(text, text)).collect();
    let mut understood = false;
    let mut recursive = false;
    let mut starts = Vec::new();
    for gnu in [false, true] {
        let Some(parsed) = parse(&words, &options, gnu) else {
            continue;
        };
        let pattern_option = parsed
            .values
            .iter()
            .any(|(key, _)| matches!(*key, "e" | "regexp" | "f" | "file"));
        let roots: Vec<_> = parsed
            .operands
            .iter()
            .skip(usize::from(!pattern_option))
            .filter_map(|operand| {
                texts
                    .iter()
                    .position(|text| std::ptr::eq(*operand, text.as_ref()))
            })
            .collect();
        let result = tree_reads(program, parsed, true).ok()?;
        understood = true;
        if result.is_some() {
            recursive = true;
            starts.extend(roots);
        }
    }
    starts.sort_unstable();
    starts.dedup();
    understood.then_some((recursive, starts))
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

/// A reader's words split into option values and operands. Operands are
/// as written; option names and values are as the parse read them.
#[derive(Default)]
struct Parsed<'s> {
    values: Vec<(&'s str, &'s str)>,
    operands: Vec<&'s str>,
    recursive: bool,
    lower_r: bool,
    /// Every single-letter flag given.
    letters: String,
    /// Every long option given without a value.
    long_flags: Vec<&'s str>,
}

/// One word for [`parse`].
#[derive(Clone, Copy)]
struct Arg<'s> {
    /// The text the parse reads: as written, or after quote removal.
    text: &'s str,
    /// The word as written.
    raw: &'s str,
    /// Every word the shell makes of it starts with a fixed character other
    /// than a dash, so none is read as an option.
    operand: bool,
    /// It can be an option's value in the next word: it stays one word, or
    /// is an operand.
    value: bool,
    /// No expansion in it can split it into several words.
    keeps_prefix: bool,
}

impl<'s> Arg<'s> {
    fn written(source: &'s str, word: Node<'_>) -> Self {
        let raw = text(source, word);
        let operand = operand(source, word);
        Self {
            text: raw,
            raw,
            operand,
            value: scalar_word(source, word) || operand,
            keeps_prefix: keeps_prefix(source, word),
        }
    }

    /// A word with no expansion, read as the program gets it.
    fn literal(raw: &'s str, text: &'s str) -> Self {
        Self {
            text,
            raw,
            operand: !text.starts_with('-'),
            value: true,
            keeps_prefix: true,
        }
    }
}

fn written_args<'s>(source: &'s str, words: &[Node<'_>]) -> Vec<Arg<'s>> {
    words
        .iter()
        .map(|word| Arg::written(source, *word))
        .collect()
}

/// Read the words the way GNU tools do, with options anywhere before `--`;
/// BSD tools read fewer words as options, so every word they read as one is
/// checked here too. `gnu` reads the letters GNU gives a value to
/// ([`Options::gnu_valued`]) with one. `None` when a word is, or may be, an
/// option that is not on the reader's list, or an option is not spelled
/// plainly.
///
/// An option's own spelling (`-n`, `--lines`) must be plain letters, digits
/// and dashes: a quote, escape or expansion in it is read differently by the
/// shell than here (`--outpu\t`, `-'o'`, `${x}-o`). A value may be quoted.
fn parse<'s>(words: &[Arg<'s>], options: &Options, gnu: bool) -> Option<Parsed<'s>> {
    let mut parsed = Parsed::default();
    let mut words = words.iter().copied();
    while let Some(word) = words.next() {
        let raw = word.text;
        if raw == "-" {
            // Standard input.
            parsed.operands.push(word.raw);
            continue;
        }
        if !raw.starts_with('-') {
            if !word.operand {
                return None;
            }
            parsed.operands.push(word.raw);
            continue;
        }
        if raw == "--" && options.double_dash {
            // Every later word is an operand, however it expands.
            parsed.operands.extend(words.map(|word| word.raw));
            break;
        }
        if let Some(long) = raw.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if !plain_option(name) || (value.is_some() && !word.keeps_prefix) {
                return None;
            }
            if options.long_optional.contains(&name)
                || (value.is_none() && options.long_flags.contains(&name))
            {
                parsed.recursive |= matches!(name, "recursive" | "dereference-recursive");
                if value.is_none() {
                    parsed.long_flags.push(name);
                }
                continue;
            }
            if !options.long_valued.contains(&name) {
                return None;
            }
            let value = match value {
                Some(value) => value,
                None => next_value(&mut words)?,
            };
            parsed.values.push((name, value));
            continue;
        }
        if options.words.contains(&raw) {
            continue;
        }
        if options.valued_words.contains(&raw) {
            next_value(&mut words)?;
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
            let gnu_value = gnu && options.gnu_valued.contains(letter);
            if options.flags.contains(letter) && !gnu_value {
                parsed.recursive |= letter == 'R';
                parsed.lower_r |= letter == 'r';
                parsed.letters.push(letter);
                continue;
            }
            let takes_next = options.valued.contains(letter) || gnu_value;
            if !takes_next && !options.attached.contains(letter) {
                return None;
            }
            let rest = &letters[index + 1..];
            let name = &letters[index..index + 1];
            if !rest.is_empty() {
                if !word.keeps_prefix {
                    return None;
                }
                parsed.values.push((name, rest));
            } else if takes_next {
                parsed.values.push((name, next_value(&mut words)?));
            }
            break;
        }
    }
    Some(parsed)
}

/// The next word as an option's value. It may start with a dash, but must
/// stay one word, or start with a fixed character other than a dash.
fn next_value<'s>(words: &mut impl Iterator<Item = Arg<'s>>) -> Option<&'s str> {
    let word = words.next()?;
    word.value.then_some(word.text)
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

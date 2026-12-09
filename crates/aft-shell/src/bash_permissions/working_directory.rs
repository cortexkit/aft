//! The access a command line needs to a working directory outside the project.

use tree_sitter::Node;

use super::executable_case::{program_name, ExecutableNames};
use crate::access_policy::AccessOperation;

/// The access a line needs to each outside folder it works in: its starting
/// folder and every `cd`, `pushd` or `popd` destination.
///
/// Many programs write in their working folder through relative paths, or by
/// what they are (`git clean`, `make`, `sed -i`, `tar x`), and name no path the
/// scanner can see. So the folder counts as written unless every command in
/// the line is a known reader below. The whole line is checked rather than
/// only the commands after a directory change, because loops, functions,
/// failed `cd`s and `||` branches can run any command in any of the line's
/// folders.
///
/// `commands` holds each command's program word as the readability check
/// decoded it (`None` when it could not) and the command's words as written.
pub(super) fn operation<'a>(
    root: Node<'_>,
    commands: impl IntoIterator<Item = (Option<&'a str>, Vec<String>)>,
    names: ExecutableNames,
    unquote: impl Fn(&str) -> String,
) -> AccessOperation {
    let only_reads = !changes_shell_state(root)
        && commands.into_iter().all(|(decoded, words)| {
            let Some(decoded) = decoded else {
                return false;
            };
            // `./cat` or `bin/ls` runs a file from the folder itself.
            if decoded.contains(['/', '\\']) {
                return false;
            }
            let program = program_name(decoded, names);
            let args: Vec<String> = words.iter().skip(1).map(|word| unquote(word)).collect();
            matches!(program.as_ref(), "cd" | "pushd" | "popd") || reads_only(&program, &args)
        });
    if only_reads {
        AccessOperation::Read
    } else {
        AccessOperation::Write
    }
}

/// Assignments, declarations and function definitions can change which
/// program a later word runs (`PATH=.`, a function named `cat`).
fn changes_shell_state(node: Node<'_>) -> bool {
    if matches!(
        node.kind(),
        "variable_assignment" | "declaration_command" | "unset_command" | "function_definition"
    ) {
        return true;
    }
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| changes_shell_state(child));
    found
}

/// Programs that read files and print, and never create, change or delete a
/// file or run another program, given these arguments.
fn reads_only(program: &str, args: &[String]) -> bool {
    match program {
        "basename" | "cat" | "cksum" | "cmp" | "cut" | "diff" | "dirname" | "du" | "echo"
        | "egrep" | "false" | "fgrep" | "grep" | "head" | "ls" | "md5sum" | "printf" | "pwd"
        | "readlink" | "realpath" | "sha1sum" | "sha256sum" | "sha512sum" | "shasum" | "stat"
        | "tail" | "test" | "tr" | "true" | "uname" | "wc" | "which" | "[" => true,
        // `file -C` writes a compiled magic file.
        "file" => !args.iter().any(|arg| {
            arg == "--compile"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('C'))
        }),
        "find" => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        // Only a subcommand right after `git`: options before it (`-c`, `-C`)
        // can run other programs or change the folder.
        "git" => {
            matches!(
                args.first().map(String::as_str),
                Some("status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "blame")
            ) && !args.iter().any(|arg| arg.starts_with("--output"))
        }
        "sed" => sed_reads_only(args),
        // `sort -o` writes its output file; a compress program runs.
        "sort" => !args.iter().any(|arg| {
            arg.starts_with("--output")
                || arg.starts_with("--compress-program")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('o'))
        }),
        _ => false,
    }
}

/// `sed` without in-place editing, script files or a script that can write
/// (`w`, `W`) or run a command (`e`). Any script holding one of those
/// letters anywhere counts, which also refuses some harmless text.
fn sed_reads_only(args: &[String]) -> bool {
    let mut scripts: Vec<&str> = Vec::new();
    let mut first_operand: Option<&String> = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            first_operand = first_operand.or_else(|| args.next());
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "expression" => match value {
                    Some(value) => scripts.push(value),
                    None => match args.next() {
                        Some(value) => scripts.push(value.as_str()),
                        None => return false,
                    },
                },
                "line-length" if value.is_none() => {
                    args.next();
                }
                "quiet" | "silent" | "regexp-extended" | "posix" | "debug" | "sandbox"
                | "null-data" | "zero-terminated" | "separate" | "unbuffered" | "line-length" => {}
                _ => return false,
            }
        } else if arg.len() > 1 && arg.starts_with('-') {
            for (index, option) in arg.char_indices().skip(1) {
                let rest = &arg[index + option.len_utf8()..];
                match option {
                    'n' | 'E' | 'r' | 's' | 'u' | 'z' => {}
                    'e' | 'l' => {
                        let value = if rest.is_empty() {
                            match args.next() {
                                Some(value) => value.as_str(),
                                None => return false,
                            }
                        } else {
                            rest
                        };
                        if option == 'e' {
                            scripts.push(value);
                        }
                        break;
                    }
                    // `-i` edits in place, `-f` reads the script from a file.
                    _ => return false,
                }
            }
        } else if first_operand.is_none() {
            first_operand = Some(arg);
        }
    }
    if scripts.is_empty() {
        match first_operand {
            Some(script) => scripts.push(script.as_str()),
            None => return false,
        }
    }
    scripts
        .iter()
        .all(|script| !script.contains(['w', 'W', 'e']))
}

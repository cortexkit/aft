//! Decide which commands need a runtime search guard from the permission grammar.

use super::{command_parts, joined_path, walk_shell_commands, ExecutableNames};
use crate::bash_parse::decode_literal_word;
use crate::bash_permissions::{
    indirect::{self, Folder},
    working_directory,
};
use aft_base::guarded_search;
use std::path::{Path, PathBuf};

pub const PROGRAMS: &[&str] = &[
    "grep", "egrep", "fgrep", "rg", "find", "fd", "ag", "ack", "du", "tree",
];

/// If the grep parser cannot recognize an option, still honor any clear
/// recursive flag. A pattern or a flag value containing `r` is not a flag.
fn grep_recursive(args: &[&[u8]]) -> bool {
    let mut option_value = None;
    for &word in args {
        if let Some(directory_action) = option_value.take() {
            if directory_action && word == b"recurse" {
                return true;
            }
            continue;
        }
        match word {
            b"--" => break,
            b"--recursive" | b"--dereference-recursive" | b"--directories=recurse" => return true,
            b"--directories" => option_value = Some(true),
            b"--regexp" | b"--file" | b"--include" | b"--exclude" | b"--exclude-dir"
            | b"--exclude-from" | b"--max-count" | b"--label" | b"--binary-files"
            | b"--context" | b"--before-context" | b"--after-context" => option_value = Some(false),
            [b'-', first, ..] if *first != b'-' => {
                for (i, flag) in word.iter().enumerate().skip(1) {
                    match flag {
                        b'r' | b'R' => return true,
                        b'e' | b'f' | b'A' | b'B' | b'C' | b'm' | b'D' | b'd' => {
                            let directory_action = *flag == b'd';
                            if i + 1 == word.len() {
                                option_value = Some(directory_action);
                            } else if directory_action && &word[i + 1..] == b"recurse" {
                                return true;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// A selection of original argv words, not transformed arguments to exec.
/// `None` means this invocation is not a recursive search.
pub fn start_operands<'a>(program: &str, args: &[&'a [u8]]) -> Option<Vec<&'a [u8]>> {
    match program {
        "grep" | "egrep" | "fgrep" => {
            if let Some((recursive, starts)) = working_directory::grep_argv_starts(program, args) {
                recursive.then(|| starts.into_iter().map(|index| args[index]).collect())
            } else {
                grep_recursive(args).then(|| pattern_operands(program, args))
            }
        }
        "find" => {
            let mut starts = Vec::new();
            let _: Result<_, std::convert::Infallible> =
                super::recursive_operands::find_start_operands(
                    args.iter().copied(),
                    |word| Some(*word),
                    |word| {
                        starts.push(word);
                        Ok(())
                    },
                );
            Some(starts)
        }
        "rg" | "fd" | "ag" | "ack" => Some(pattern_operands(program, args)),
        "du" | "tree" => Some(
            args.iter()
                .copied()
                .filter(|word| !word.starts_with(b"-"))
                .collect(),
        ),
        _ => None,
    }
}

fn pattern_operands<'a>(program: &str, args: &[&'a [u8]]) -> Vec<&'a [u8]> {
    let mut operands = Vec::new();
    let mut options = true;
    let mut pattern_option = false;
    let mut value = None;
    let mut ambiguous = false;
    for &word in args {
        if let Some(path_value) = value.take() {
            if path_value {
                operands.push((word, true));
            }
            continue;
        }
        if !options || !word.starts_with(b"-") || word == b"-" {
            operands.push((word, std::mem::take(&mut ambiguous)));
            continue;
        }
        let (key, attached) = word
            .iter()
            .position(|&byte| byte == b'=')
            .map_or((word, None), |at| (&word[..at], Some(&word[at + 1..])));
        match key {
            b"--" => options = false,
            b"--files" if program == "rg" => pattern_option = true,
            b"-e" | b"-f" | b"--regexp" | b"--file" if program != "fd" => {
                pattern_option = true;
                value = attached.is_none().then_some(false);
            }
            [b'-', b'e' | b'f', _, ..] if program != "fd" => pattern_option = true,
            b"--base-directory" | b"--search-path" if program == "fd" => {
                if let Some(path) = attached {
                    operands.push((path, true));
                } else {
                    value = Some(true);
                }
            }
            b"-g" | b"--glob" | b"--iglob" | b"--exclude" | b"--ignore-file" | b"-C" | b"-A"
            | b"-B" | b"--context" | b"-m" | b"--max-count" | b"--extension" | b"--type"
            | b"-t" => value = attached.is_none().then_some(false),
            b"-e" if program == "fd" => value = attached.is_none().then_some(false),
            [b'-', letters @ ..]
                if !letters.is_empty()
                    && letters
                        .iter()
                        .all(|letter| b"FHiINnqSsilUuvwL".contains(letter)) => {}
            _ => {
                // An unfamiliar option could consume a folder operand, or
                // leave it alone. Do not silently hide that named folder.
                if let Some(path) = attached {
                    operands.push((path, true));
                } else {
                    ambiguous = true;
                }
            }
        }
    }
    operands
        .into_iter()
        .filter_map(|(word, ambiguous)| {
            if pattern_option || ambiguous {
                Some(word)
            } else {
                pattern_option = true;
                None
            }
        })
        .collect()
}

#[derive(Default)]
pub struct Scan {
    pub needs_guard: bool,
    pub named_paths: Vec<PathBuf>,
    pub possible_starts: Vec<PathBuf>,
}

pub fn scan(command: &str, cwd: &Path, home: &Path) -> Scan {
    let mut scan = Scan::default();
    inspect(command, Some(cwd), cwd, home, false, 0, &mut scan);
    scan
}

/// A sandbox covers the whole shell, so paths named by neighboring commands
/// must stay open as well as paths named by the search itself.
#[cfg(target_os = "macos")]
pub fn neighboring_paths(command: &str, cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    walk_shell_commands(command, cwd, &[], &Path::is_dir, &mut |node, tracked, _| {
        if node.kind() == "command" {
            let words: Vec<_> = command_parts(command, node)
                .into_iter()
                .map(|part| part.text)
                .collect();
            let Some(name) = words.first().and_then(|word| decode_literal_word(word)) else {
                return;
            };
            if PROGRAMS.contains(&super::basename(&name)) || !delegated(&words).scripts.is_empty() {
                return;
            }
            paths.extend(words.iter().skip(1).filter_map(|word| {
                named_path(word, decode_literal_word(word).as_deref(), tracked, home)
            }));
        }
    });
    paths
}

/// Whether `command` spells `folder` somewhere, also behind `$HOME` or in an
/// assignment that a later search uses. The scan can't tell where such a
/// search starts, so without this the sandbox would close a folder that the
/// command means.
#[cfg(any(target_os = "macos", test))]
pub fn mentions(command: &str, home: &Path, folder: &Path) -> bool {
    let plain = |text: &str| text.replace(['"', '\'', '\\'], "").to_lowercase();
    let command = plain(command);
    let folder_text = folder.to_string_lossy();
    let mut spellings = vec![plain(&folder_text)];
    if let Ok(tail) = folder.strip_prefix(home) {
        let tail = plain(&tail.to_string_lossy());
        spellings.extend(["~/", "$home/", "${home}/"].map(|start| format!("{start}{tail}")));
    }
    spellings.iter().any(|spelling| {
        command.match_indices(spelling.as_str()).any(|(at, _)| {
            // `~/Documents2` is another folder.
            !command[at + spelling.len()..]
                .starts_with(|next: char| next.is_alphanumeric() || "_-.".contains(next))
        })
    })
}

fn inspect(
    command: &str,
    cwd: Option<&Path>,
    initial: &Path,
    home: &Path,
    input_paths: bool,
    depth: usize,
    scan: &mut Scan,
) {
    if depth > indirect::MAX_DEPTH {
        return;
    }
    walk_shell_commands(
        command,
        cwd.unwrap_or(initial),
        &[],
        &Path::is_dir,
        &mut |node, tracked, _| {
            if node.kind() != "command" {
                return;
            }
            let tracked = tracked.filter(|_| cwd.is_some());
            let parts = command_parts(command, node);
            let words: Vec<_> = parts.into_iter().map(|part| part.text).collect();
            let Some(name) = words.first().and_then(|word| decode_literal_word(word)) else {
                return;
            };
            let name = super::program_name(&name, ExecutableNames::HOST);
            let args = &words[1..];
            // Absolute and relative executable paths do not use PATH, so a
            // search by path (such as /usr/bin/find) bypasses the shim.
            if !name.contains('/') && PROGRAMS.contains(&name.as_ref()) {
                let modeled = working_directory::recursive_reads(node, command, &[], &name);
                let roots = match modeled {
                    Ok(Some(reads)) => Some(reads.roots),
                    _ => predicted_paths(&name, args),
                };
                if let Some(roots) = roots {
                    let mut starts = Vec::new();
                    let mut unknown = input_paths || tracked.is_none();
                    for word in &roots {
                        let literal = decode_literal_word(word);
                        let path = named_path(word, literal.as_deref(), tracked, home);
                        if let Some(path) = path {
                            starts.push(path);
                        } else {
                            unknown |= literal.is_none() || tracked.is_none();
                        }
                    }
                    scan.named_paths.extend(starts.iter().cloned());
                    if let Some(tracked) = tracked {
                        starts.push(tracked.to_path_buf());
                    }
                    if unknown {
                        starts.push(home.to_path_buf());
                    }
                    if unknown || !guarded_search::omitted(home, &starts).is_empty() {
                        scan.needs_guard = true;
                        scan.possible_starts.extend(starts);
                    }
                }
            }
            for script in delegated(&words)
                .scripts
                .into_iter()
                .filter(|script| !script.remote)
            {
                let next_cwd = match script.folder {
                    Some(Folder::Literal(folder)) => path_argument(&folder, tracked),
                    Some(Folder::Unknown) => None,
                    None => tracked
                        .filter(|_| script.same_directory)
                        .map(Path::to_path_buf),
                };
                inspect(
                    &script.code,
                    next_cwd.as_deref(),
                    initial,
                    home,
                    script.input_paths,
                    depth + 1,
                    scan,
                );
            }
        },
    );
}

fn delegated(words: &[String]) -> indirect::Delegation {
    indirect::inspect(
        words,
        words.iter().map(|_| true),
        false,
        false,
        ExecutableNames::HOST,
        false,
        false,
        false,
    )
}

fn predicted_paths(program: &str, words: &[String]) -> Option<Vec<String>> {
    let decoded: Vec<_> = words
        .iter()
        .map(|word| decode_literal_word(word).unwrap_or_else(|| word.clone()))
        .collect();
    let args: Vec<_> = decoded.iter().map(|word| word.as_bytes()).collect();
    Some(
        start_operands(program, &args)?
            .into_iter()
            .map(|root| {
                // Keep the original text so the caller can still identify expansions.
                args.iter()
                    .position(|arg| std::ptr::eq(*arg, root))
                    .map_or_else(
                        || String::from_utf8_lossy(root).into_owned(),
                        |index| words[index].clone(),
                    )
            })
            .collect(),
    )
}

fn path_argument(word: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if word.is_empty() || word.starts_with('-') || word == "{}" {
        return None;
    }
    let path = joined_path(word, cwd)?;
    aft_base::path_resolution::resolve(&path, false)
}

fn named_path(
    word: &str,
    literal: Option<&str>,
    cwd: Option<&Path>,
    home: &Path,
) -> Option<PathBuf> {
    if let Some(tail) = word.strip_prefix("~/") {
        decode_literal_word(tail)
            .map(|tail| aft_base::path_identity::lexical_normalize(&home.join(tail)))
    } else if word == "~" {
        Some(home.to_path_buf())
    } else {
        literal.and_then(|word| path_argument(word, cwd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_search_argv_does_not_confuse_patterns_with_named_starts() {
        for (program, argv, expected) in [
            (
                "grep",
                &[b"-rn".as_slice(), b"Documents", b"."][..],
                &[b".".as_slice()][..],
            ),
            (
                "egrep",
                &[b"-Rne".as_slice(), b"Documents", b"Libraries\xff"][..],
                &[b"Libraries\xff".as_slice()][..],
            ),
            (
                "find",
                &[b"-L".as_slice(), b".", b"-name", b"Documents"][..],
                &[b".".as_slice()][..],
            ),
            (
                "find",
                &[b"-f".as_slice(), b"Documents", b"-print"][..],
                &[b"Documents".as_slice()][..],
            ),
            (
                "rg",
                &[b"--files".as_slice(), b"Documents"][..],
                &[b"Documents".as_slice()][..],
            ),
            (
                "rg",
                &[b"-n".as_slice(), b"Documents", b"."][..],
                &[b".".as_slice()][..],
            ),
            (
                "fd",
                &[b"--base-directory=Documents".as_slice(), b"pattern"][..],
                &[b"Documents".as_slice()][..],
            ),
        ] {
            assert_eq!(
                start_operands(program, argv).as_deref(),
                Some(expected),
                "{program}: {argv:?}"
            );
        }
        assert_eq!(start_operands("grep", &[b"-e", b"-r", b"Documents"]), None);
    }

    #[test]
    fn guarded_search_follows_permission_parser_cwd_and_wrappers() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let cwd = home.join("project");
        std::fs::create_dir(&cwd).unwrap();
        for line in [
            "grep -rn needle ..",
            "command grep -r needle ..",
            "find .. -name '*.txt'",
            "timeout 5 rg needle ..",
            "printf '%s\\n' .. | xargs grep -rn needle",
            "cd $EMPTY; find . -name '*.txt'",
            "for start in ..; do find \"$start\"; done",
        ] {
            assert!(scan(line, &cwd, &home).needs_guard, "{line}");
        }
        for line in [
            "printf 'find ~'",
            "grep needle ..",
            "grep -e '-r' input.txt",
            "grep -rn needle .",
            "command grep -r needle .",
            "find . -name 'Desktop'",
            "/usr/bin/find ..",
        ] {
            assert!(!scan(line, &cwd, &home).needs_guard, "{line}");
        }
    }

    #[test]
    fn guarded_search_knows_a_folder_named_through_home_or_a_variable() {
        let home = Path::new("/Users/ana");
        let documents = home.join("Documents");
        for command in [
            "find \"$HOME/Documents\" -name '*.txt'",
            "find \"$HOME\"/Documents/work",
            "grep -rn needle ${HOME}/documents",
            "DIR=\"$HOME/Documents\"; find \"$DIR\"",
            "D=~/Documents && cd $D && rg needle",
            "rg needle '/Users/ana/Documents'",
        ] {
            assert!(mentions(command, home, &documents), "{command}");
        }
        for command in [
            "cd $EMPTY; find . -name Documents",
            "find $HOME -name '*.txt'",
            "grep -rn needle $HOME/Documents2",
            "find ~/Downloads",
        ] {
            assert!(!mentions(command, home, &documents), "{command}");
        }
        let cloud = home.join("Library/Mobile Documents");
        assert!(mentions(
            "find \"$HOME/Library/Mobile\\ Documents\"",
            home,
            &cloud
        ));
        assert!(!mentions("find $HOME/Library", home, &cloud));
    }

    #[test]
    #[ignore = "launch planning measurement, not a timing assertion"]
    fn guarded_search_planning_scale() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let project = home.join("project");
        std::fs::create_dir(&project).unwrap();

        for (label, count, lines, expected) in [
            (
                "ordinary",
                241_483,
                &["git status --short", "printf 'hello\\n'", "cargo check"][..],
                false,
            ),
            (
                "project search",
                37_754,
                &["find . -name '*.rs'", "grep -rn needle .", "rg TODO src"][..],
                false,
            ),
            (
                "potentially broad",
                1_300,
                &[
                    "cd $EMPTY; find .",
                    "command grep -r needle ..",
                    "rg TODO ~",
                ][..],
                true,
            ),
        ] {
            let start = std::time::Instant::now();
            let guarded = (0..count)
                .filter(|index| scan(lines[index % lines.len()], &project, &home).needs_guard)
                .count();
            let elapsed = start.elapsed();
            assert_eq!(guarded, if expected { count } else { 0 });
            eprintln!(
                "{label}: {count} commands, {guarded} need guard, {:.2} us/command",
                elapsed.as_secs_f64() * 1e6 / count as f64
            );
        }
    }
}

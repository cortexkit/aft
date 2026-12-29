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

/// A grep pattern or a flag argument may contain `r`; only options count.
pub fn recursive(program: &str, args: impl IntoIterator<Item = impl AsRef<[u8]>>) -> bool {
    if !matches!(program, "grep" | "egrep" | "fgrep") {
        return PROGRAMS.contains(&program);
    }
    let mut option_value = None;
    for arg in args {
        let word = arg.as_ref();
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
                let roots = match &modeled {
                    Ok(Some(reads)) => reads.roots.as_slice(),
                    _ => args,
                };
                let literal: Vec<_> = roots.iter().map(|word| decode_literal_word(word)).collect();
                if matches!(modeled, Ok(Some(_)))
                    || recursive(
                        &name,
                        args.iter().filter_map(|word| decode_literal_word(word)),
                    )
                {
                    let mut starts = Vec::new();
                    let mut unknown = input_paths || tracked.is_none();
                    for (word, literal) in roots.iter().zip(literal) {
                        let path = if let Some(tail) = word.strip_prefix("~/") {
                            decode_literal_word(tail).map(|tail| home.join(tail))
                        } else if word == "~" {
                            Some(home.to_path_buf())
                        } else {
                            literal
                                .as_deref()
                                .and_then(|word| path_argument(word, tracked))
                        };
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
            let delegated = indirect::inspect(
                &words,
                words.iter().map(|_| true),
                false,
                false,
                ExecutableNames::HOST,
                false,
                false,
                false,
            );
            for script in delegated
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

fn path_argument(word: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if word.is_empty() || word.starts_with('-') || word == "{}" {
        return None;
    }
    let path = joined_path(word, cwd)?;
    aft_base::path_resolution::resolve(&path, false)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

//! Directory operands followed by the command itself, not just directories
//! in which the shell happens to be working.

use super::{literal_path_target, path_arg_target, record_omitted_target, PathArgTarget};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::path::Path;

use super::super::{copy_options, created_links::Settled, folder_options};

pub(super) mod copy_landing;

pub(super) fn copy_recurses(head: &str, reading: &copy_options::Reading) -> bool {
    match head {
        "cp" => reading.has(&["-a", "-r", "-R", "--archive", "--recursive"]),
        "rsync" => reading.has(&["-a", "-r", "--archive", "--recursive"]),
        _ => false,
    }
}

pub(super) fn file_command_scope(head: &str, words: &[&str]) -> GrantKind {
    let letters = match head {
        "rm" => "rR",
        "chmod" | "chown" | "chgrp" => "R",
        _ => return GrantKind::File,
    };
    if words
        .iter()
        .map_while(|word| {
            let word = decode_literal_word(word);
            (word.as_deref() != Some("--")).then_some(word)
        })
        .flatten()
        .any(|word| {
            word == "--recursive"
                || word.strip_prefix('-').is_some_and(|options| {
                    options.chars().all(|c| c.is_ascii_alphabetic())
                        && options.contains(|c| letters.contains(c))
                })
        })
    {
        GrantKind::Subtree
    } else {
        GrantKind::File
    }
}

pub(super) fn collect(head: &str, words: &[&str], cwd: Option<&Path>, settled: Settled<'_>) {
    use AccessOperation::{Read, Write};

    match head {
        "find" => {
            let operation = if words
                .iter()
                .any(|word| decode_literal_word(word).as_deref() == Some("-delete"))
            {
                Write
            } else {
                Read
            };
            let mut words = words.iter().copied();
            let mut rooted = false;
            while let Some(word) = words.next() {
                match decode_literal_word(word).as_deref() {
                    Some(
                        "-H" | "-L" | "-P" | "-E" | "-X" | "-s" | "-x" | "-O0" | "-O1" | "-O2"
                        | "-O3" | "--",
                    ) if !rooted => continue,
                    Some("-f") => {
                        if let Some(path) = words.next() {
                            report(path_arg_target(path, cwd), operation);
                        }
                        rooted = true;
                    }
                    Some(text) if text.starts_with(['-', '(', '!', ')', ',']) => break,
                    _ => {
                        rooted = true;
                        report(path_arg_target(word, cwd), operation);
                    }
                }
            }
            if !rooted {
                report(literal_path_target(".", cwd), operation);
            }
        }
        "rsync" => {
            let decoded: Vec<_> = words.iter().map(|word| decode_literal_word(word)).collect();
            for reading in copy_options::readings(head, &decoded).into_iter().flatten() {
                if !copy_recurses(head, &reading) {
                    continue;
                }
                let Some((destination, sources)) = reading.split() else {
                    continue;
                };
                if sources.is_empty() {
                    if let Some(source) = destination.as_deref().filter(|path| !remote(path)) {
                        report(literal_path_target(source, cwd), Read);
                    }
                    continue;
                }
                for source in sources.iter().flatten().filter(|path| !remote(path)) {
                    report(literal_path_target(source, cwd), Read);
                }
                if let Some(destination) = destination.as_deref().filter(|path| !remote(path)) {
                    let target = literal_path_target(destination, cwd);
                    if !copy_landing::rsync(&reading, sources, destination, &target, cwd, settled) {
                        report(target, Write);
                    }
                }
            }
        }
        "zip" | "scp" => {
            let Some((sources, destination)) = folder_options::recursive_copy_operands(head, words)
            else {
                return;
            };
            let local = |word| !decode_literal_word(word).is_some_and(|path| remote(&path));
            for source in sources
                .iter()
                .copied()
                .filter(|word| head == "zip" || local(word))
            {
                report(path_arg_target(source, cwd), Read);
            }
            if let Some(destination) = destination.filter(|word| local(word)) {
                let target = path_arg_target(destination, cwd);
                if !copy_landing::scp(&sources, destination, &target, cwd, settled) {
                    report(target, Write);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn report(target: PathArgTarget, operation: AccessOperation) {
    let record = |path: &Path| record_omitted_target(path, operation, GrantKind::Subtree);
    match target {
        PathArgTarget::Path(path) => record(&path),
        PathArgTarget::Paths(paths) => paths.iter().for_each(|path| record(path)),
        _ => {}
    }
}

fn remote(path: &str) -> bool {
    if cfg!(windows) && Path::new(path).has_root() {
        return false;
    }
    path.split_once(':')
        .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::bash_permissions::scan::{capture_omitted_targets, scan_with_project_root};
    use AccessOperation::{Read, Write};

    #[test]
    fn recursive_operand_capture_retains_tree_roots_and_operations() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let source = root.join("source");
        std::fs::create_dir(&source).unwrap();
        let destination = root.join("destination");

        for (command, operation, copies_tree) in [
            ("cp -r source destination", Read, true),
            ("cp -R source destination", Read, true),
            ("cp -a source destination", Read, true),
            ("cp --recursive source destination", Read, true),
            ("rsync -r source destination", Read, true),
            ("rsync -a source destination", Read, true),
            ("scp -r source destination", Read, true),
            ("ditto source destination", Read, true),
            ("tar cf archive.tar source", Read, false),
            ("tar -C source -cf archive.tar .", Read, false),
            ("zip -qr archive.zip source", Read, false),
            ("find source -name example", Read, false),
            ("du -s source", Read, false),
            ("grep -r -- pattern source", Read, false),
            ("grep --recursive -e pattern source", Read, false),
            ("ls -R source", Read, false),
            ("rm -rf source", Write, false),
            ("chmod -R u+w source", Write, false),
        ] {
            let (_, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                targets.iter().any(|target| {
                    target.path == source
                        && target.kind == GrantKind::Subtree
                        && target.operation == operation
                }),
                "{command}: {targets:?}"
            );
            if copies_tree {
                assert!(
                    targets.iter().any(|target| {
                        target.path == destination
                            && target.kind == GrantKind::Subtree
                            && target.operation == Write
                    }),
                    "{command}: {targets:?}"
                );
            }
        }
    }

    #[test]
    fn recursive_copy_captures_the_landing_trees_not_the_container() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        for folder in ["assets", "other", "dest"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        for (command, expected) in [
            ("cp -r assets .", &["assets"][..]),
            ("cp -r assets newname", &["newname"]),
            ("cp -r assets fresh/", &["fresh"]),
            ("cp -r assets other dest", &["dest/assets", "dest/other"]),
            ("cp -r -t dest assets", &["dest/assets"]),
            ("cp -rT assets dest", &["dest"]),
            ("cp -r assets/ dest", &["dest"]),
            ("cp -r \"$source\" dest", &["dest"]),
            ("cp -r --parents assets dest", &["dest"]),
            ("chmod u+w dest && cp -r assets dest", &["dest"]),
            ("rsync -a assets dest/", &["dest/assets"]),
            ("rsync -a assets/ dest/", &["dest"]),
            ("rsync -a --partial-dir stash assets dest/", &["dest"]),
            ("scp -r assets dest", &["dest/assets"]),
            ("ditto assets dest", &["dest"]),
        ] {
            let (_, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            let mut writes: Vec<_> = targets
                .iter()
                .filter(|target| target.kind == GrantKind::Subtree && target.operation == Write)
                .map(|target| target.path.clone())
                .collect();
            writes.sort();
            writes.dedup();
            assert_eq!(
                writes,
                expected
                    .iter()
                    .map(|path| root.join(path))
                    .collect::<Vec<_>>(),
                "{command}: {targets:?}"
            );
        }
    }

    #[test]
    fn recursive_copy_with_glob_keeps_the_whole_destination() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let destination = root.join("dest");
        std::fs::create_dir_all(root.join("assets/source")).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let (_, targets) =
            capture_omitted_targets(|| scan_with_project_root("cp -r assets/* dest", &root, &root));
        assert!(targets.iter().any(|target| {
            target.path == destination
                && target.operation == Write
                && target.kind == GrantKind::Subtree
        }));
    }

    #[test]
    fn recursive_operand_capture_does_not_promote_cwd_or_nonrecursive_operands() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("source")).unwrap();
        for command in [
            "pwd",
            "cd source && pwd",
            "cp source/x destination",
            "cp -- source -r",
            "grep -- -r source",
            "scp -P 22 source destination",
        ] {
            let (_, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(!targets.is_empty(), "{command}");
            assert!(
                targets.iter().all(|target| target.kind == GrantKind::File),
                "{command}: {targets:?}"
            );
        }
    }
}

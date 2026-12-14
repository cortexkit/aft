//! Directory operands followed by the command itself, not just directories
//! in which the shell happens to be working.
//!
//! The escape check reads these trees for protected paths, so it must know
//! all of them. Where the scan can't tell what a recursive reader or copier
//! reads (an option it doesn't know, a word with an expansion, a tree too
//! large to walk), the result is an error, which keeps an ask in place of a
//! silent pass.

use super::{literal_path_target, path_arg_target, record_omitted_target, PathArgTarget};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::path::Path;

use super::super::copied_links::{follow_links, Budget, Unknown};
use super::super::working_directory::TreeReads;
use super::super::{copy_options, folder_options};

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
        .map(|word| decode_literal_word(word))
        .take_while(|word| word.as_deref() != Some("--"))
        .any(|word| {
            // A word with an expansion may be any option, `-r` too.
            word.is_none_or(|word| {
                word == "--recursive"
                    || word.strip_prefix('-').is_some_and(|options| {
                        options.chars().all(|c| c.is_ascii_alphabetic())
                            && options.contains(|c| letters.contains(c))
                    })
            })
        })
    {
        GrantKind::Subtree
    } else {
        GrantKind::File
    }
}

/// Record the trees `head` reads or writes as a whole with these words
/// (and, for a modeled recursive reader, `readers`), for the escape check.
pub(super) fn collect(
    head: &str,
    words: &[&str],
    readers: &Result<Option<TreeReads>, ()>,
    cwd: Option<&Path>,
    budget: &mut Budget,
) -> Result<(), Unknown> {
    use AccessOperation::{Read, Write};

    match readers {
        Ok(Some(reads)) => {
            // A reader given no folder walks its working folder.
            let here = [".".to_owned()];
            let roots = if reads.roots.is_empty() {
                &here[..]
            } else {
                &reads.roots[..]
            };
            for root in roots {
                report(
                    path_arg_target(root, cwd),
                    Read,
                    reads.follows_links,
                    budget,
                )?;
            }
        }
        Ok(None) => {}
        Err(()) => return Err(Unknown::Tree),
    }
    let decoded: Vec<_> = words.iter().map(|word| decode_literal_word(word)).collect();
    // These parsers read a word with an expansion as an operand, but it may
    // as well be an option (`-r`, `-L`) or a tree the scan can't place.
    if matches!(head, "cp" | "rsync" | "scp" | "zip") && decoded.iter().any(Option::is_none) {
        return Err(Unknown::Tree);
    }
    match head {
        "find" => {
            let operation = if decoded
                .iter()
                .any(|word| word.as_deref() == Some("-delete"))
            {
                Write
            } else {
                Read
            };
            // `-L` before the roots, or `-follow` anywhere, follows links.
            let follows = decoded
                .iter()
                .any(|word| matches!(word.as_deref(), Some("-L" | "-follow")));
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
                            report(path_arg_target(path, cwd), operation, follows, budget)?;
                        }
                        rooted = true;
                    }
                    Some(text) if text.starts_with(['-', '(', '!', ')', ',']) => break,
                    _ => {
                        rooted = true;
                        report(path_arg_target(word, cwd), operation, follows, budget)?;
                    }
                }
            }
            if !rooted {
                report(literal_path_target(".", cwd), operation, follows, budget)?;
            }
        }
        "cp" => {
            let readings = copy_options::readings(head, &decoded).ok_or(Unknown::Tree)?;
            for reading in readings {
                // The source trees themselves are recorded with the other
                // operands; only links inside them need a walk here.
                if !copy_recurses(head, &reading) || !reading.has(&["-L", "--dereference"]) {
                    continue;
                }
                if let Some((_, sources)) = reading.split() {
                    for source in sources.iter().flatten() {
                        report(literal_path_target(source, cwd), Read, true, budget)?;
                    }
                }
            }
        }
        "rsync" => {
            let readings = copy_options::readings(head, &decoded).ok_or(Unknown::Tree)?;
            for reading in readings {
                if !copy_recurses(head, &reading) {
                    continue;
                }
                let follows = reading.has(&[
                    "-L",
                    "-k",
                    "--copy-links",
                    "--copy-dirlinks",
                    "--copy-unsafe-links",
                ]);
                let Some((destination, sources)) = reading.split() else {
                    continue;
                };
                if sources.is_empty() {
                    if let Some(source) = destination.as_deref().filter(|path| !remote(path)) {
                        report(literal_path_target(source, cwd), Read, follows, budget)?;
                    }
                    continue;
                }
                for source in sources.iter().flatten().filter(|path| !remote(path)) {
                    report(literal_path_target(source, cwd), Read, follows, budget)?;
                }
                if let Some(destination) = destination.as_deref().filter(|path| !remote(path)) {
                    report(literal_path_target(destination, cwd), Write, false, budget)?;
                }
            }
        }
        "zip" | "scp" => {
            // `zip -R` walks the working folder for files matching its
            // patterns.
            let patterns = head == "zip"
                && decoded.iter().flatten().any(|word| {
                    word == "--recurse-patterns"
                        || (!word.starts_with("--")
                            && word
                                .strip_prefix('-')
                                .is_some_and(|letters| letters.contains('R')))
                });
            if patterns {
                report(literal_path_target(".", cwd), Read, true, budget)?;
            }
            // `scp -r` follows every link it meets, and `zip -r` does too
            // unless given `-y`. The scan doesn't look for `-y`, so zip
            // counts as following either way.
            for (word, operation) in folder_options::recursive_copy_paths(head, words) {
                let follows = operation == Read;
                report(
                    folder_options::target(&word, cwd),
                    operation,
                    follows,
                    budget,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Record `target` as a tree accessed with `operation`, and with `follows`
/// also where the links inside it lead.
fn report(
    target: PathArgTarget,
    operation: AccessOperation,
    follows: bool,
    budget: &mut Budget,
) -> Result<(), Unknown> {
    let mut record = |path: &Path| {
        record_omitted_target(path, operation, GrantKind::Subtree);
        if follows {
            follow_links(path, operation, budget)
        } else {
            Ok(())
        }
    };
    match target {
        PathArgTarget::Path(path) => record(&path),
        PathArgTarget::Paths(paths) => paths.iter().try_for_each(|path| record(path)),
        PathArgTarget::RelativeToUnknown => Err(Unknown::Folder),
        PathArgTarget::Dynamic => Err(Unknown::Tree),
        PathArgTarget::None => Ok(()),
    }
}

pub(in super::super) fn remote(path: &str) -> bool {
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

    /// A project holding `private/denied.txt`, and `assets` whose links lead
    /// to `private` directly, through `other`, and back to `assets` itself.
    fn linked_project() -> (tempfile::TempDir, std::path::PathBuf) {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        for folder in ["private", "assets", "other"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        std::fs::write(root.join("private/denied.txt"), "secret").unwrap();
        std::fs::write(root.join("assets/logo.txt"), "asset").unwrap();
        std::os::unix::fs::symlink(root.join("private"), root.join("assets/link")).unwrap();
        std::os::unix::fs::symlink("../other", root.join("assets/hop")).unwrap();
        std::os::unix::fs::symlink("../private", root.join("other/inner")).unwrap();
        std::os::unix::fs::symlink(".", root.join("assets/loop")).unwrap();
        (project, root)
    }

    fn reads_tree(targets: &[crate::access_policy::AccessGrant], tree: &Path) -> bool {
        targets.iter().any(|target| {
            target.path == tree && target.kind == GrantKind::Subtree && target.operation == Read
        })
    }

    #[test]
    fn quoted_recursive_flags_record_the_tree_they_read() {
        let (_project, root) = linked_project();
        let private = root.join("private");
        for command in [
            "grep '-r' pattern private",
            "grep \"-r\" pattern private",
            "grep -\\r pattern private",
            "grep -'r'n pattern private",
            "grep '--recursive' pattern private",
            "grep -d 'recurse' pattern private",
            "ls '-R' private",
            "du '-s' private",
            "grep -rn pattern private",
        ] {
            let (asks, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(reads_tree(&targets, &private), "{command}: {targets:?}");
            assert!(
                !asks.iter().any(|ask| ask.unreadable),
                "{command}: {asks:?}"
            );
        }
    }

    #[test]
    fn link_following_tree_reads_record_where_the_links_lead() {
        let (_project, root) = linked_project();
        let (private, other) = (root.join("private"), root.join("other"));
        for command in [
            "scp -r assets dest",
            "grep -R pattern assets",
            "grep --dereference-recursive pattern assets",
            "cp -RL assets dest",
            "cp -r --dereference assets dest",
            "zip -r out.zip assets",
            "tar -chf out.tar assets",
            "tar --dereference -cf out.tar assets",
            "ditto assets dest",
            "find -L assets -name x",
            "du -L assets",
            "ls -RL assets",
        ] {
            let (asks, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                reads_tree(&targets, &private),
                "{command}: {targets:?} {asks:?}"
            );
            assert!(reads_tree(&targets, &other), "{command}: {targets:?}");
            // With `tar -h` the scan can't tell where a relative link inside
            // the archived tree lands once extracted, so it already reports
            // the line as unreadable; only the recorded trees are checked.
            if !command.starts_with("tar ") {
                assert!(
                    !asks.iter().any(|ask| ask.unreadable),
                    "{command}: {asks:?}"
                );
            }
        }
        // These copy a link as a link, or skip it, so only `assets` is read.
        for command in [
            "grep -r pattern assets",
            "cp -r assets dest",
            "rsync -a assets dest",
            "tar -cf out.tar assets",
            "find assets -name x",
            "du assets",
            "ls -R assets",
        ] {
            let (_, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                reads_tree(&targets, &root.join("assets")),
                "{command}: {targets:?}"
            );
            assert!(!reads_tree(&targets, &private), "{command}: {targets:?}");
        }
    }

    #[test]
    fn unclear_tree_reads_keep_an_unreadable_ask_in_the_escape_check() {
        let (_project, root) = linked_project();
        for command in [
            "grep -r \"$p\" private",
            "grep \"$o\" pattern private",
            "grep --frobnicate -r pattern private",
            "grep -r pattern pri\"$v\"",
            "ls -R \"$d\"",
            "du --files0-from=list",
            "find \"$d\" -name x",
            "scp \"$o\" assets dest",
            "rsync \"$o\" assets dest",
            "zip \"$o\" out.zip assets",
            "tar -T list -cf out.tar",
            "tar --files-from=list -cf out.tar",
            "tar -cf out.tar \"$d\"",
            // The scan's rsync options leave out the ones that follow links,
            // so these lines are unreadable in every scan.
            "rsync -aL assets dest",
            "rsync -rk assets dest",
            "rsync -r --copy-unsafe-links assets dest",
            // So is find's `-follow` predicate.
            "find assets -follow -name x",
        ] {
            let (asks, _) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(asks.iter().any(|ask| ask.unreadable), "{command}: {asks:?}");
        }
    }

    #[test]
    fn undecodable_words_make_file_commands_recursive() {
        assert_eq!(
            file_command_scope("rm", &["\"$o\"", "x"]),
            GrantKind::Subtree
        );
        assert_eq!(file_command_scope("rm", &["'-r'", "x"]), GrantKind::Subtree);
        assert_eq!(file_command_scope("rm", &["--", "\"$o\""]), GrantKind::File);
        assert_eq!(file_command_scope("rm", &["-f", "x"]), GrantKind::File);
    }
}

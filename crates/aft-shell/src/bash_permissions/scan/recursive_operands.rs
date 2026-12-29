//! Directory operands followed by the command itself, not just directories
//! in which the shell happens to be working.
//!
//! The escape check reads these trees for protected paths, so it must know
//! all of them. Where the scan can't tell what a recursive reader or copier
//! reads (an option it doesn't know, a word with an expansion, a tree too
//! large to walk), the result is an error, which keeps an ask in place of a
//! silent pass.

use super::{
    literal_path_target, path_arg_target, record_listed_tree, record_omitted_target, PathArgTarget,
};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::decode_literal_word;
use std::path::Path;

use super::super::copied_links::{follow_links, linked_files, Budget, Unknown};
use super::super::created_links::{holds_links, Settled};
use super::super::working_directory::TreeReads;
use super::super::{copy_options, folder_options};

pub(super) mod copy_landing;
mod zip_names;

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
/// `names_read`: a command after it in a pipe opens the files it names.
pub(super) fn collect(
    head: &str,
    words: &[&str],
    names_read: bool,
    readers: &Result<Option<TreeReads>, ()>,
    cwd: Option<&Path>,
    settled: Settled<'_>,
    budget: &mut Budget,
) -> Result<(), Unknown> {
    use AccessOperation::{Read, Write};

    let runs = find_program(head, words);
    // `ls`, `du` and a plain `find` tell only names and sizes.
    let lists = !names_read && matches!(head, "ls" | "du" | "find") && runs.is_none();
    let report = |target: PathArgTarget, operation, follows: bool, budget: &mut Budget| {
        if lists && !follows && operation == Read {
            if let PathArgTarget::Path(path) = &target {
                record_listed_tree(path);
                return Ok(());
            }
        }
        report(target, operation, follows, budget)
    };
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
    // No question is asked about the files these two read, but a login file
    // among them must be seen.
    if matches!(head, "rsync" | "sed") {
        for word in decoded.iter().flatten() {
            if let PathArgTarget::Path(path) = literal_path_target(word, cwd) {
                if path.is_file() {
                    record_omitted_target(&path, Read, GrantKind::File);
                }
            }
        }
    }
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
            let report = |target: PathArgTarget, operation, follows: bool, budget: &mut Budget| {
                // The program `find` runs opens a link it is given. Only the
                // files such links lead to count, as far as the walk gets:
                // most programs run this way never meet one.
                if let (Some(false), PathArgTarget::Path(root)) = (runs, &target) {
                    for file in linked_files(root) {
                        record_omitted_target(&file, Read, GrantKind::File);
                    }
                }
                report(target, operation, follows, budget)
            };
            let rooted = find_start_operands(
                words.iter().copied(),
                |word| decode_literal_word(word),
                |path| report(path_arg_target(path, cwd), operation, follows, budget),
            )?;
            if !rooted {
                report(literal_path_target(".", cwd), operation, follows, budget)?;
            }
        }
        "cp" => {
            let readings = copy_options::readings(head, &decoded).ok_or(Unknown::Tree)?;
            for reading in readings {
                // The source trees themselves are recorded with the other
                // operands; only links inside them need a walk here. GNU cp
                // follows every link with `-L`, and also when it makes hard
                // links (`-rl`) unless told otherwise; any `-l` counts here.
                let follows = reading.has(&["-L", "--dereference", "-l", "--link"]);
                if !copy_recurses(head, &reading) || !follows {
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
                // `--files-from` reads the files a list names below each
                // source, recursive or not, and `--remote-option` (`-M`)
                // passes options the scan doesn't read to the other side.
                if reading.has(&["--files-from", "--remote-option", "-M"]) {
                    return Err(Unknown::Tree);
                }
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
                    let target = literal_path_target(destination, cwd);
                    if !copy_landing::rsync(&reading, sources, destination, &target, cwd, settled)
                        .is_some_and(copy_landing::Landing::record)
                    {
                        report(target, Write, false, budget)?;
                    }
                }
            }
        }
        "zip" | "scp" => {
            if head == "zip" && zip_names::walks_cwd(&decoded).map_err(|()| Unknown::Tree)? {
                report(literal_path_target(".", cwd), Read, true, budget)?;
            }
            // `scp -r` follows every link it meets, and `zip -r` does too
            // unless given `-y`. The scan doesn't look for `-y`, so zip
            // counts as following either way.
            let Some((sources, destination)) = folder_options::recursive_copy_operands(head, words)
            else {
                return Ok(());
            };
            let local = |word| !decode_literal_word(word).is_some_and(|path| remote(&path));
            for source in sources
                .iter()
                .copied()
                .filter(|word| head == "zip" || local(word))
            {
                report(path_arg_target(source, cwd), Read, true, budget)?;
            }
            if let Some(destination) = destination.filter(|word| local(word)) {
                let target = path_arg_target(destination, cwd);
                if !copy_landing::scp(&sources, destination, &target, cwd, settled)
                    .is_some_and(copy_landing::Landing::record)
                {
                    report(target, Write, false, budget)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// A `find` expression begins after its starting points. Reuse this boundary
/// for runtime argv, where the words have already had their quotes removed.
pub(super) fn find_start_operands<T, W: AsRef<[u8]>, E>(
    mut words: impl Iterator<Item = T>,
    literal: impl Fn(&T) -> Option<W>,
    mut report: impl FnMut(T) -> Result<(), E>,
) -> Result<bool, E> {
    let mut rooted = false;
    while let Some(word) = words.next() {
        match literal(&word).as_ref().map(AsRef::as_ref) {
            Some(
                b"-H" | b"-L" | b"-P" | b"-E" | b"-X" | b"-s" | b"-x" | b"-O0" | b"-O1" | b"-O2"
                | b"-O3" | b"--",
            ) if !rooted => continue,
            Some(b"-f") => {
                if let Some(path) = words.next() {
                    report(path)?;
                }
                rooted = true;
            }
            Some([b'-' | b'(' | b'!' | b')' | b',', ..]) => break,
            _ => {
                rooted = true;
                report(word)?;
            }
        }
    }
    Ok(rooted)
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
            // Links that the line itself makes or moves here aren't on disk
            // yet, so they can't be followed.
            if path.to_str().is_none_or(|text| holds_links(text, None)) {
                return Err(Unknown::Tree);
            }
            follow_links(path, operation, budget)
        } else {
            Ok(())
        }
    };
    match target {
        PathArgTarget::Path(path) => record(&path),
        PathArgTarget::Paths(paths, process) => {
            paths.iter().try_for_each(|path| record(path))?;
            process.is_empty().then_some(()).ok_or(Unknown::Folder)
        }
        PathArgTarget::RelativeToUnknown => Err(Unknown::Folder),
        PathArgTarget::Dynamic => Err(Unknown::Tree),
        PathArgTarget::None => Ok(()),
    }
}

/// For a `find` that runs a program: whether that program is known to work on
/// the names alone, without opening the file a link leads to.
fn find_program(head: &str, words: &[&str]) -> Option<bool> {
    if head != "find" {
        return None;
    }
    let mut words = words.iter().map(|word| decode_literal_word(word));
    words.find(|word| {
        matches!(
            word.as_deref(),
            Some("-exec" | "-execdir" | "-ok" | "-okdir")
        )
    })?;
    Some(matches!(
        words.next().flatten().as_deref(),
        Some("basename" | "dirname" | "echo" | "ls" | "mv" | "rm" | "rmdir" | "unlink")
    ))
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

    /// The shell reads another folder there than the scan would, so no root
    /// can be recorded and the line asks for the exact command.
    #[test]
    fn a_recursive_read_through_a_process_folder_asks_for_the_exact_command() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::os::unix::fs::symlink("/proc/self", root.join("me")).unwrap();
        let line = "grep -r x m*/cwd";
        let (asks, targets) =
            capture_omitted_targets(|| scan_with_project_root(line, &root, &root));
        assert!(
            asks.iter()
                .any(|ask| ask.reason.is_some() && ask.patterns == [line]),
            "{asks:?} {targets:?}"
        );
    }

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

    /// The program before the copy may add names that the wildcard matches.
    #[test]
    fn recursive_copy_with_unknown_glob_keeps_the_whole_destination() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let destination = root.join("dest");
        std::fs::create_dir_all(root.join("assets/source")).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let (_, targets) = capture_omitted_targets(|| {
            scan_with_project_root("make; cp -r assets/* dest", &root, &root)
        });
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
            "cp -r \"$source\" dest",
            "make; cp -r assets/* dest",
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

    /// An option that takes a value takes it, separate or attached, so the
    /// value is never read as an option that stops the walk, and one tar or
    /// GNU tool reading a value where another reads a flag counts both ways.
    #[test]
    fn option_values_never_hide_the_trees_a_command_walks() {
        let (_project, root) = linked_project();
        let (private, other) = (root.join("private"), root.join("other"));
        for (command, tree) in [
            // `--no-recursion` is the pattern `--exclude` takes.
            ("tar -cf out.tar --exclude --no-recursion private", &private),
            // GNU reads `80` and `3` as values and walks the working folder.
            ("ls -R -w 80", &root),
            ("grep -r -C 3 pattern", &root),
            // BSD grep follows links with `-S`, and GNU cp makes hard links
            // to what links lead to with `-rl`.
            ("grep -rS pattern assets", &other),
            ("cp -rl assets dest", &other),
        ] {
            let (asks, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                reads_tree(&targets, tree),
                "{command}: {targets:?} {asks:?}"
            );
            assert!(
                !asks.iter().any(|ask| ask.unreadable),
                "{command}: {asks:?}"
            );
        }
        // A recursive flag decides alone; the value of `-d` is not needed.
        let (asks, targets) = capture_omitted_targets(|| {
            scan_with_project_root("grep -r -d \"$M\" pattern private", &root, &root)
        });
        assert!(reads_tree(&targets, &private), "{targets:?}");
        assert!(!asks.iter().any(|ask| ask.unreadable), "{asks:?}");
        // These read as unreadable elsewhere in the scan: an exclude list
        // named `--no-recursion`, and an option after a member. Either way
        // the walk is never missed; GNU tar stops recursing only for the
        // members after `--no-recursion`.
        for command in [
            "tar -c -X --no-recursion -f out.tar private",
            "tar cXf --no-recursion out.tar private",
            "tar -cf out.tar private --no-recursion",
        ] {
            let (asks, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                reads_tree(&targets, &private) || asks.iter().any(|ask| ask.unreadable),
                "{command}: {targets:?} {asks:?}"
            );
        }
    }

    #[test]
    fn option_values_the_scan_cannot_read_keep_an_unreadable_ask() {
        let (_project, root) = linked_project();
        for command in [
            // The value decides whether grep walks the folder.
            "grep -d \"${MODE:-recurse}\" pattern private",
            "grep --directories=\"$M\" pattern private",
            "grep --directories \"$M\" pattern private",
            "grep -d\"$M\" pattern private",
            // One tar reads the next word as a value, the other as an option.
            "tar -c -L --no-recursion -f out.tar private",
            "tar -cLf out.tar private",
            // Names and options from elsewhere.
            "zip -r -@ out.zip",
            "zip -r --names-stdin out.zip",
            "zip --recurse out.zip assets",
            "zip -r out.zip assets -x @list",
            "zip -r -O -- -@ in.zip",
            "rsync --files-from=list . dest",
            "rsync -a -M--copy-links assets dest",
            "find -D tree private -name x",
            "find -files0-from list -name x",
        ] {
            let (asks, _) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(asks.iter().any(|ask| ask.unreadable), "{command}: {asks:?}");
        }
    }

    /// zip's option values and the words after `--` are not options, so an
    /// `@` there, or a file named `--names-stdin`, leaves the line readable.
    #[test]
    fn zip_option_values_and_files_after_dashes_stay_readable() {
        let (_project, root) = linked_project();
        for command in [
            "zip -Orelease@2.zip existing.zip assets/logo.txt",
            "zip out.zip -- --names-stdin",
            "zip -r -Orelease@2.zip existing.zip assets",
        ] {
            let (asks, targets) =
                capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
            assert!(
                !asks.iter().any(|ask| ask.unreadable),
                "{command}: {asks:?}"
            );
            if command.starts_with("zip -r ") {
                assert!(
                    reads_tree(&targets, &root.join("private")),
                    "{command}: {targets:?}"
                );
            }
        }
    }
}

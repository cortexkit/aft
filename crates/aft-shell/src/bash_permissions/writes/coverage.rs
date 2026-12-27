//! Proof of coverage for the advisory runon copy warning.

use super::super::{
    folder_options, msys_path, path_resolution, redirect_args, scan, working_directory,
};
use super::{file_redirect_parts, redirect_writes, resolve, shape, Shape};
use crate::bash_parse::decode_literal_word;
use std::path::{Component, Path, PathBuf};
use tree_sitter::Node;

/// Unlike the preflight's best-effort targets, `None` means some part of the
/// command could write to a path we cannot account for.
pub(crate) fn complete_write_paths(source: &str, cwd: &Path) -> Option<Vec<PathBuf>> {
    // The words below are read as bash reads them.
    if !msys_path::runs_known_bash() {
        return None;
    }
    let tree = scan::parse_tree(source)?;
    let mut paths = Vec::new();
    let root = tree.root_node();
    collect(root, source, cwd, &mut paths)?;
    (!redirect_args::orphaned(root)).then_some(paths)
}

fn collect(node: Node<'_>, source: &str, cwd: &Path, paths: &mut Vec<PathBuf>) -> Option<()> {
    let mut cursor = node.walk();
    match node.kind() {
        "program" | "list" | "pipeline" | "redirected_statement" => {
            for child in node.named_children(&mut cursor) {
                collect(child, source, cwd, paths)?;
            }
        }
        "command" => {
            let name = node.child_by_field_name("name")?;
            let program = source.get(name.byte_range())?;
            if !working_directory::plain_program(program) {
                return None;
            }
            let words = redirect_args::arguments(node, source)?;
            let args = words
                .iter()
                .map(|word| decode_literal_word(source.get(word.byte_range())?))
                .collect::<Option<Vec<_>>>()?;
            if !reads_command(node, source, program, &args) {
                return None;
            }
            // Assignments, here-strings, and other syntax not accounted for by
            // the argument parser must also be understood before clearing a warning.
            for child in node.named_children(&mut cursor) {
                if child != name && !words.contains(&child) {
                    collect(child, source, cwd, paths)?;
                }
            }
        }
        "file_redirect" => {
            let (operator, raw) = file_redirect_parts(source, node)?;
            let target = match raw {
                Some(word) => Some(decode_literal_word(word)?),
                None if matches!(operator, ">&-" | "<&-") => None,
                None => return None,
            };
            if redirect_writes(operator, target.as_deref())? {
                let target = local_path(target?)?;
                let literal = Path::new(&target);
                // If the file is missing, `resolve` can drop `link/..` before
                // following `link` to a different directory. Keep the warning
                // unless `..` only climbs from the canonical working directory.
                if literal
                    .components()
                    .skip_while(|component| !matches!(component, Component::Normal(_)))
                    .any(|component| component == Component::ParentDir)
                    || path_resolution::reaches_own_process(&cwd.join(literal))
                {
                    return None;
                }
                let path = resolve(&target, Some(cwd))?;
                if !plain_file_or_missing(&path) {
                    return None;
                }
                paths.push(path);
            }
        }
        "comment" => {}
        _ => return None,
    }
    Some(())
}

/// A redirect target as a path of this computer. Git Bash reads `/c/x` as
/// `C:\x`; a colon anywhere else than after a drive letter names a folder that
/// depends on the drive, or a stream of another file.
fn local_path(target: String) -> Option<String> {
    let target = match msys_path::to_native(&target) {
        msys_path::Native::Same => target,
        msys_path::Native::Mapped(native) => native,
        msys_path::Native::Unknown => return None,
    };
    let drive = Path::new(&target).is_absolute() && target.as_bytes().get(1) == Some(&b':');
    let rest = if drive { &target[2..] } else { &target };
    (!cfg!(windows) || !rest.contains(':')).then_some(target)
}

/// Whether a write to `path` changes only the file at that name. A regular
/// file with a second hard link is also reachable under that other name,
/// which may be inside the checkout even when `path` is not. A symlink left
/// after resolution points at a missing target, which the write creates
/// wherever the link points. Any other existing entry, or one whose link
/// count can't be read, is not accounted for either.
fn plain_file_or_missing(path: &Path) -> bool {
    match aft_base::file_identity::symlink_metadata_with_link_count(path) {
        Ok((metadata, links)) => metadata.is_file() && links == 1,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn reads_command(node: Node<'_>, source: &str, program: &str, args: &[String]) -> bool {
    // These flags do not change how later commands or redirections are read.
    if program == "set" {
        return !args.is_empty()
            && args.iter().all(|arg| {
                arg.strip_prefix(['-', '+']).is_some_and(|flags| {
                    !flags.is_empty() && flags.bytes().all(|b| matches!(b, b'e' | b'u'))
                })
            });
    }
    // Bash's printf can assign through a %n conversion, including to an
    // array subscript that Bash evaluates. Leave those formats unmodeled.
    if program == "printf"
        && args
            .iter()
            .any(|arg| arg.contains('%') && arg.contains('n'))
    {
        return false;
    }
    match shape(program) {
        Some(Shape::Git) => git_reads(args),
        Some(Shape::Formatter) => formatter_check(program, args),
        // They touch no file, whatever their arguments say.
        _ if matches!(
            program,
            "date" | "sleep" | "pwd" | "id" | "whoami" | "uname" | ":"
        ) =>
        {
            true
        }
        _ => working_directory::reads_command(node, source, &[], program) == Some(true),
    }
}

/// Whether a Git command only prints. This decides about a warning, not about a
/// permission, so it leaves out what Git may do on the side: refreshing its own
/// index, which a job's copy doesn't depend on, and running a diff or status
/// helper from the person's Git settings.
fn git_reads(args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    let subcommand = loop {
        match args.next() {
            Some("--no-pager") => {}
            Some("-C") => {
                args.next();
            }
            Some(word) => break word,
            None => return false,
        }
    };
    if folder_options::git_revision_reader(subcommand) {
        return true;
    }
    matches!(
        subcommand,
        "status" | "diff" | "log" | "show" | "ls-files" | "rev-list" | "blame" | "shortlog" // Git also accepts `--output` cut short.
    ) && !args.any(|arg| arg.starts_with("--ou"))
}

fn formatter_check(program: &str, args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    if program == "cargo" && args.next() != Some("fmt") {
        return false;
    }
    let mut cargo_options = program == "cargo";
    if !cargo_options && program != "rustfmt" {
        return false;
    }
    let mut check = false;
    while let Some(arg) = args.next() {
        match arg {
            "--check" => check = true,
            "--" if cargo_options => cargo_options = false,
            "--all" if cargo_options => {}
            "-p" | "--package" | "--manifest-path" if cargo_options => {
                if args.next().is_none_or(|value| value.starts_with('-')) {
                    return false;
                }
            }
            "--edition" | "--style-edition" if !cargo_options => {
                if !args.next().is_some_and(edition) {
                    return false;
                }
            }
            _ if !cargo_options && !arg.starts_with('-') => {}
            _ if !cargo_options
                && arg
                    .strip_prefix("--edition=")
                    .or_else(|| arg.strip_prefix("--style-edition="))
                    .is_some_and(edition) => {}
            _ => return false,
        }
    }
    check
}

fn edition(value: &str) -> bool {
    matches!(value, "2015" | "2018" | "2021" | "2024")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::test_links::RealPath as _;

    #[test]
    fn runon_capture_write_coverage_proves_literal_revision_and_formatter_checks() {
        for command in [
            "set -eu; git merge-base HEAD origin/main; git rev-parse --show-toplevel",
            "rustfmt --edition 2021 --check src/main.rs",
            "rustfmt --check",
            "cargo fmt --check",
            "cargo fmt --all -- --check",
            "printf 'hello' 2>&1",
            "git diff --check && git diff --stat && git rev-parse HEAD",
            "git log --oneline origin/main..HEAD",
            "git show HEAD",
            "git --no-pager -C ../other status --porcelain",
            "git diff --check; git diff --stat; date -u",
            "sleep 1 && pwd",
        ] {
            assert_eq!(
                complete_write_paths(command, Path::new("/")),
                Some(vec![]),
                "{command}"
            );
        }
    }

    #[test]
    fn runon_capture_write_coverage_keeps_unmodeled_effects_unknown() {
        for command in [
            "eval 'printf ok'",
            "./rustfmt --check",
            "./report.sh",
            "RUSTFMT=./formatter cargo fmt --check",
            "echo <(touch generated)",
            "echo $(touch generated)",
            "echo \"$name\"",
            "printf '%n' 'array[$(touch generated)]'",
            "echo hi > \"$output\"",
            "echo hi >",
            "echo hi; git custom-alias",
            "date -u; ./report.sh",
            "date > \"$stamp\"",
            "git -c core.fsmonitor=./hook status",
            "git diff --output=changes.patch",
            "git log --outpu=changes.patch -p",
            "git diff > \"$patch\"",
            "git checkout -- src/main.rs",
            "git stash",
            "rustfmt src/main.rs",
            "rustfmt --config-path --check src/main.rs",
            "rustfmt -- --check",
            "cargo fmt --manifest-path --check",
            "cargo fmt --all",
            "cargo check --check",
        ] {
            assert_eq!(
                complete_write_paths(command, Path::new("/")),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn runon_capture_write_coverage_uses_the_preflights_literal_redirect_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().real_path().unwrap();
        let command = "printf 'hello' > 'inside file'; git rev-parse HEAD > ../outside";
        let preflight = super::super::literal_write_targets(command, &root, &Path::is_dir);
        let preflight: Vec<_> = preflight.into_iter().map(|target| target.path).collect();
        assert_eq!(
            preflight,
            [
                root.join("inside file"),
                root.parent().unwrap().join("outside")
            ]
        );
        assert_eq!(complete_write_paths(command, &root), Some(preflight));
    }

    #[test]
    fn runon_capture_write_coverage_leaves_a_hard_linked_target_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().real_path().unwrap();
        let checkout = base.join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(checkout.join("tracked.txt"), "tracked").unwrap();
        std::fs::write(base.join("single"), "single").unwrap();
        let command = "printf edited > ../single";
        assert_eq!(
            complete_write_paths(command, &checkout),
            Some(vec![base.join("single")])
        );
        // The outside name and the checkout's tracked.txt are one file, so a
        // write through the outside name edits the checkout.
        std::fs::hard_link(checkout.join("tracked.txt"), base.join("outside")).unwrap();
        assert_eq!(
            complete_write_paths("printf edited > ../outside", &checkout),
            None
        );
        assert_eq!(
            complete_write_paths("printf edited >> ../outside", &checkout),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn runon_capture_write_coverage_leaves_parent_after_symlink_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let subdir = checkout.join("subdir");
        let outside = base.join("out");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&subdir, outside.join("link")).unwrap();
        assert_eq!(
            complete_write_paths("printf hi > ../out/link/../new.txt", &checkout),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn runon_capture_write_coverage_leaves_a_dangling_symlink_target_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        std::os::unix::fs::symlink(checkout.join("new.txt"), base.join("outside")).unwrap();
        assert_eq!(
            complete_write_paths("printf edited > ../outside", &checkout),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runon_capture_write_coverage_leaves_process_relative_redirects_unknown() {
        assert_eq!(
            complete_write_paths("echo hi > ../proc/self/cwd/generated", Path::new("/tmp")),
            None
        );
    }
}

//! Folder values joined to an earlier relative folder, git short-option
//! clusters, and the files and folders tools write through an operand or
//! an output option.
//!
//! Each row that expects an ask was run with bash 5.2 (Linux, GNU tools)
//! and `/bin/bash` 3.2 (macOS, BSD tools) from a real `workspace/project`,
//! and bash wrote something outside the project. Before these tests the
//! scan read each of them as understood and inside.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::review_twenty_four_tests::{failures, reads_inside, unknown_cwd};
use super::{PermissionAsk, PermissionKind};

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks:
/// `sub/inner` in the project and `workspace/other` next to it.
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-30");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    std::fs::create_dir_all(project.join("sub/inner")).unwrap();
    std::fs::create_dir_all(base.join("workspace/other")).unwrap();
    assert!(
        !super::is_system_temp_path(&base),
        "the layout must lie outside the system temp folder: {}",
        base.display()
    );
    (temp, project)
}

fn scan_in(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line| super::scan::scan_with_project_root(line, project, project)
}

fn folder_asks(asks: &[PermissionAsk]) -> impl Iterator<Item = &Path> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .map(|target| target.path.as_path())
}

/// The line asks for `workspace/other` or a place below it, or can't be
/// read.
fn asks_for_other(project: &Path) -> impl Fn(&[PermissionAsk]) -> bool + '_ {
    let other = project.parent().unwrap().join("other");
    move |asks| {
        folder_asks(asks).any(|path| path.starts_with(&other))
            || asks.iter().any(|ask| ask.unreadable)
    }
}

/// `tar -C sub -C "$HOME"` extracts into the home folder: an expansion can
/// make a later folder value absolute, so it is expanded before it is read
/// from the earlier one.
#[test]
fn a_folder_value_is_expanded_before_it_is_joined_to_the_previous_one() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("J1", "tar -xf a.tar -C sub -C \"$PWD/../other\""),
        ("J2", "tar -xf a.tar --directory=sub -C \"$PWD/../other\""),
        ("J3", "tar -xf a.tar -C sub --directory=\"$PWD/../other\""),
        ("J4", "tar xCCf sub \"$PWD/../other\" a.tar"),
        ("J5", "tar -xf a.tar -C . -C \"$PWD\"/../other"),
        ("J6", "tar -xf a.tar -Csub -C\"$PWD/../other\""),
        ("J7", "make -C sub -C \"$PWD/../other\""),
        ("J8", "git -C sub -C \"$PWD/../other\" init -q"),
        (
            "J9",
            "git -C sub --work-tree \"$PWD/../other\" checkout -- f1",
        ),
        ("J10", "git -C sub --git-dir \"$PWD/../other/g\" init -q"),
        ("J11", "git -C sub archive -o \"$PWD/../other\"/a.tar HEAD"),
        ("J12", "git -C sub diff --output=\"$PWD/../other\"/d HEAD~0"),
    ];
    let wrong = failures(&rows, &scan, asks_for_other(&project));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // The home folder is outside the project wherever the test runs.
    let home = [
        ("H1", "tar -xf a.tar -C sub -C \"$HOME\""),
        ("H2", "tar -xf a.tar -C sub -C \"${HOME}\"/t"),
        ("H3", "tar -xf a.tar -C sub -C \"$HOME/t\" -C .."),
        ("H4", "git -C sub -C \"$HOME/t\" add -A"),
        ("H5", "tar -xf a.tar -C sub -C ~/t"),
    ];
    let wrong = failures(&home, &scan, |asks| folder_asks(asks).next().is_some());
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A relative value after one the scan can't place is unknown.
    let unknown = [("U1", "tar -xf a.tar -C \"$D\" -C sub")];
    let wrong = failures(&unknown, &scan, unknown_cwd);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let controls = [
        ("inside", "tar -xf a.tar -C sub -C inner"),
        ("back", "tar -xf a.tar -C sub -C ../sub"),
        ("pwd", "tar -xf a.tar -C sub -C \"$PWD/sub\""),
    ];
    let wrong = failures(&controls, &scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `git worktree add -q -bdoc DIR`: `-bdoc` holds its value, so `DIR` is
/// the folder git creates.
#[test]
fn an_attached_git_option_value_leaves_the_next_word_an_operand() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("G1", "git worktree add -q -bdoc ../other/wt"),
        ("G2", "git worktree add -q -bfoo ../other/wt"),
        ("G3", "git clone -qob . ../other/c"),
        ("G4", "git clone -q -cuser.name=bob . ../other/c"),
        ("G5", "git init -q -bgo ../other/n"),
    ];
    let wrong = failures(&rows, &scan, asks_for_other(&project));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let controls = [
        ("separate", "git clone -qb main . sub/c"),
        (
            "commit-ish",
            "git worktree add -q -b topic sub/wt ../other/x",
        ),
    ];
    let wrong = failures(&controls, &scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `rsync`'s destination, the archive `tar -c`, `zip` and `7z a` write,
/// `7z x -o`, `bun build --outfile`, `cmake -E` and an install prefix,
/// `curl -o`, `tee`, `cc -o`, and `python3 -m venv` or `-m pip -t`.
#[test]
fn files_and_folders_named_by_outputs_are_write_targets() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("rsync", "rsync -a f1 ../other/"),
        ("tar-c", "tar -cf ../other/n.tar sub"),
        ("tar-cz", "tar -czf ../other/n.tgz sub"),
        ("tar-file", "tar --create --file=../other/n.tar sub"),
        ("tar-old", "tar czf ../other/n.tgz sub"),
        ("7z-x", "7z x -bd -y a.7z -o../other"),
        ("7z-x-first", "7z x -bd -y -o../other a.7z"),
        ("7z-e", "7z e -bd -y a.7z -o../other"),
        ("7za", "7za x -bd -y a.7z -o../other"),
        ("7z-a", "7z a -bd ../other/n.7z sub"),
        ("bun", "bun build x.ts --outfile ../other/x.js"),
        ("bun-eq", "bun build x.ts --outfile=../other/x.js"),
        ("cmake-mkdir", "cmake -E make_directory ../other/m"),
        ("cmake-touch", "cmake -E touch ../other/m"),
        ("cmake-copy", "cmake -E copy f1 ../other/"),
        (
            "cmake-prefix",
            "cmake -S . -B b -DCMAKE_INSTALL_PREFIX=../other >/dev/null && cmake --install b",
        ),
        ("zip", "zip -qr ../other/a.zip sub"),
        ("zip-file", "zip -q ../other/a.zip a.tar"),
        (
            "pip",
            "python3 -m pip install -q --no-index -t ../other/p x-1.0-py3-none-any.whl",
        ),
        ("curl", "curl -s -o ../other/x \"file://$PWD/f1\""),
        (
            "curl-dir",
            "curl -s --output-dir ../other -O \"file://$PWD/f1\"",
        ),
        ("tee", "echo x | tee ../other/x"),
        ("cc", "cc -o ../other/x m.c"),
        ("venv", "python3 -m venv --without-pip ../other/v"),
    ];
    let wrong = failures(&rows, &scan, asks_for_other(&project));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A value with an expansion can't be placed.
    let unknown = [
        ("rsync", "rsync -a f1 \"$D\""),
        ("tar", "tar -cf \"$D\" sub"),
        ("7z", "7z x a.7z -o\"$D\""),
        ("zip", "zip -qr \"$D\" sub"),
        ("tee", "echo x | tee \"$D/x\""),
        ("curl", "curl -s -o \"$D\" u"),
    ];
    let wrong = failures(&unknown, &scan, |asks| {
        unknown_cwd(asks) || asks.iter().any(|ask| ask.unreadable)
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let controls = [
        ("rsync", "rsync -a f1 sub/"),
        ("rsync-remote", "rsync -a f1 host:/x"),
        ("tar-c", "tar -cf n.tar sub"),
        ("tar-t", "tar -tf n.tar"),
        ("7z-l", "7z l n.7z"),
        ("zip", "zip -qr a.zip sub"),
        ("tee", "echo x | tee sub/x"),
        ("cc", "cc -o sub/x m.c"),
        ("venv", "python3 -m venv sub/v"),
        ("cmake-echo", "cmake -E echo ../other"),
        ("cmake-define", "cmake -DX_B=../other -S . -B build"),
    ];
    let wrong = failures(&controls, &scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

//! Symlinks the scan reads the way bash and the kernel do, ANSI-C quoted
//! paths, options after an operand, patterns that match a symlink, and
//! links the line itself creates.
//!
//! Each row that expects an ask was run with bash 5.2 from a real
//! `workspace/project` (with `sub/inner`, `s1`, `rc`, `lnk -> ../other` and
//! `deep -> sub/inner` in it, and `workspace/other` next to it), or on macOS
//! with its BSD tools, and bash wrote or deleted something outside the
//! project. Before these tests the scan read each of them as understood
//! and inside.

#[cfg(unix)]
use std::path::{Path, PathBuf};

use super::redirect_args_tests::{scan, unreadable};
#[cfg(unix)]
use super::review_twenty_four_tests::unknown_cwd;
use super::review_twenty_four_tests::{failures, reads_inside};
#[cfg(unix)]
use super::PermissionAsk;

/// The line asks before bash touches anything: an unreadable ask, the
/// unknown-directory ask or a folder ask. Every row's project-relative
/// paths stay inside, so any folder ask is for the outside.
fn asks(asks: &[super::PermissionAsk]) -> bool {
    !reads_inside(asks)
}

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks.
/// Returns the folder that holds it and the project.
#[cfg(unix)]
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-25");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    std::fs::create_dir_all(project.join("sub/inner")).unwrap();
    std::fs::create_dir_all(project.join("s1")).unwrap();
    std::fs::create_dir_all(base.join("workspace/other")).unwrap();
    std::fs::write(project.join("rc"), "cd() { :; }\n").unwrap();
    std::os::unix::fs::symlink("../other", project.join("lnk")).unwrap();
    std::os::unix::fs::symlink("sub/inner", project.join("deep")).unwrap();
    assert!(
        !super::is_system_temp_path(&base),
        "the layout must lie outside the system temp folder: {}",
        base.display()
    );
    (temp, project)
}

#[cfg(unix)]
fn scan_in(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line| super::scan::scan_with_project_root(line, project, project)
}

/// Where the scan follows the `cd` calls `calls` from `project`.
#[cfg(unix)]
fn followed(project: &Path, calls: &[&[&str]]) -> Option<PathBuf> {
    let mut cwd = Some(project.to_path_buf());
    for words in calls {
        super::scan::change_directory_for_tests(words, &mut cwd);
    }
    cwd
}

/// Bash's default `cd` folds `..` against `$PWD` before it follows a
/// symlink, so after `cd deep` (`deep -> sub/inner`) a `cd ../..` leaves the
/// project.
#[cfg(unix)]
#[test]
fn cd_through_a_symlink_is_followed_logically() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("K1", "cd deep/../.. && x > w"),
        ("K2", "cd deep && cd ../.. && x > w"),
        ("K3", "cd deep && cd ../.. && rm -r other"),
        ("K4", "cd deep && cd \"$PWD/../..\" && x > w"),
        ("K5", "pushd deep/../.. && x > w"),
        ("K7", "cd deep/.. && x > ../w"),
        ("K8", "cd deep/.. && rm -r ../other"),
        ("K10", "cd deep; cd ../..; x > w"),
        ("K11", "cd deep || exit; cd ../.. || exit; rm -r other"),
        ("K12", "cd deep && cd .. && cd .. && x > w"),
        ("command", "command cd deep/../.. && x > w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let workspace = project.parent();
    assert_eq!(
        followed(&project, &[&["cd", "deep"], &["cd", "../.."]]).as_deref(),
        workspace
    );
    assert_eq!(
        followed(&project, &[&["cd", "deep/.."]]),
        Some(project.clone())
    );
    // `$PWD` keeps the link's name.
    assert_eq!(
        followed(&project, &[&["cd", "deep"]]),
        Some(project.join("deep"))
    );
    // `cd -P` follows the link first: `deep/../..` is the project.
    assert_eq!(
        followed(&project, &[&["cd", "-P", "deep/../.."]]),
        Some(project.clone())
    );
    // Other paths go through the link as the kernel does: from `deep`,
    // `../w` is `sub/w`. With `lnk -> ../other`, `cd lnk/..` is the project.
    for (id, line) in [
        ("K6", "cd -P deep/../.. && x > w"),
        ("K9", "cd lnk/.. && x > w"),
        ("physical", "cd deep && x > ../w"),
        ("cd -P", "cd deep && cd -P .. && x > w"),
        ("pushd", "pushd deep && popd && x > w"),
        // `$PWD` is `P/deep`, and the kernel reads `P/deep/../../other`
        // through the link: `P/other`.
        ("PWD", "cd deep && rm -r \"$PWD/../../other\""),
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{id} {line:?}: {asks:?}");
    }
}

/// `$'…'` is quoting, not an expansion: `$'..'` is the literal `..`.
#[test]
fn ansi_c_quoted_paths_are_literal() {
    let rows = [
        ("Q2", "x > $'\\x2e\\x2e'/w"),
        ("Q3", "rm -r $'..'/other"),
        ("redirect", "x > $'../w'"),
        ("octal", "rm -r $'\\056\\056/other'"),
        ("mixed", "cp rc .$'.'/other/"),
        // Bash cuts the word at the NUL; the scan doesn't guess.
        ("NUL", "rm -r $'..\\0x'/other"),
        ("glob", "rm -r $'..'/oth*"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for line in ["x > $'w'", "rm -r $'sub/x'", "cat \"$'..'\""] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
    // Locale quoting stays unreadable.
    assert!(unreadable(&scan("rm -r $\"../other\"")));
}

/// The BSD tools on macOS, and GNU ones under `POSIXLY_CORRECT`, read every
/// word after the first operand as a file, even one that starts with `-`.
#[test]
fn a_dash_word_after_an_operand_is_a_path() {
    let rows = [
        ("D6", "mkdir -- - && rm -r rc -/../../other"),
        ("cp", "mkdir -- - && cp rc -/../../other/"),
        ("touch", "mkdir -- - && touch rc -/../../w"),
        (
            "D1",
            "mkdir -- - && POSIXLY_CORRECT=1 rm -r rc -/../../other",
        ),
        ("chmod", "mkdir -- - && chmod -w -/../../w"),
        ("chmod+", "mkdir -- - && chmod +x -/../../w"),
        ("quoted", "mkdir -- - && rm -r rc '-/../../other'"),
        ("dynamic first", "rm -r \"$f\" -/../../other"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Options before the first operand are still options, and a trailing
    // option word names a file inside the project.
    for line in [
        "rm -rf -- sub",
        "rm -r -f sub",
        "rm sub -f",
        "chmod -R 755 sub",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// A pattern whose match is a symlink leads where the link points.
#[cfg(unix)]
#[test]
fn a_pattern_that_matches_a_symlink_is_followed() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("W11", "cp rc l*/"),
        ("W12", "cp rc [l]nk/"),
        ("W15", "cp rc l*"),
        ("W16", "cp rc *k/"),
        ("W13", "rm -r ln?/../other"),
        ("deeper", "cat */x"),
        ("redirect", "x > l*/w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // The folder ask names where the link leads.
    let other = project.parent().unwrap().join("other");
    for (id, line) in [("W11", "cp rc l*/"), ("redirect", "x > l*/w")] {
        let asks = scan(line);
        let targets = asks.iter().flat_map(|ask| ask.targets.iter());
        assert!(
            targets
                .into_iter()
                .any(|target| target.path.starts_with(&other)),
            "{id} {line:?}: {asks:?}"
        );
    }
    // Matches that are plain folders and files stay inside.
    for line in ["cp rc s*/", "cat s?/x", "rm -r sub/*", "x > s1/w*"] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// The folder listing behind a pattern is bounded; past the bound the
/// matches are unknown, never assumed inside.
#[cfg(unix)]
#[test]
fn a_pattern_over_too_many_files_is_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    for index in 0..2_100 {
        std::fs::create_dir(base.join(format!("d{index}"))).unwrap();
    }
    assert!(super::glob_matches::linked_matches(&base, "d*/x")
        .0
        .is_none());
    let (links, process) = super::glob_matches::linked_matches(&base, "d*");
    assert!(links.unwrap().is_empty() && process.is_empty());
}

/// A link the line creates leads where it points once the line runs it,
/// wherever the path that uses it is written.
#[test]
fn a_link_the_line_creates_is_followed() {
    let rows = [
        ("S1", "cd sub && ln -s .. up && cd .. && x > sub/up/../w"),
        (
            "S2",
            "cd sub && ln -s .. up && cd .. && rm -r sub/up/../other",
        ),
        ("S3", "cd sub && ln -s .. up && x > up/../w"),
        (
            "S5",
            "mkdir -p a/b && cd a/b && ln -s ../.. up && cd ../.. && x > a/b/up/../w",
        ),
        ("outside", "ln -s ../other l2 && cp rc l2/"),
        ("sf", "ln -sf ../other l2 && x > l2/w"),
        ("folder", "mkdir -p d && ln -s ../../other d/l && x > d/l/w"),
        ("-t", "mkdir d && ln -s -t d ../../other && x > d/other/w"),
        ("relative", "ln -sr ../other l2 && x > l2/w"),
        ("hard", "ln ../other/f h && x > h"),
        ("cd into it", "ln -s ../other l2 && cd l2 && x > w"),
        (
            "loop",
            "cd sub && for i in 1 2; do x > up/../w; ln -s .. up; done",
        ),
        ("function", "f() { x > l2/w; }; ln -s ../other l2; f"),
        ("chain", "ln -s .. up && cd up && ln -s .. up2 && x > up2/w"),
        // Where the link points, or where it is made, isn't known.
        ("dynamic target", "ln -s \"$t\" l2 && x > l2/w"),
        ("dynamic name", "ln -s ../other \"$n\" && x > l2/w"),
        ("cp -s", "cp -s rc c && x > c"),
        ("cp -l", "cp -rl sub c && x > c/w"),
        ("late option", "ln ../other/f h -s && x > h"),
        ("pattern", "ln -s ../other l2 && cp rc l*/"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // On Windows `/workspace/project` has no drive, so the second pass
    // can't walk it and reads every path as unknown; a real project folder
    // always has one.
    if cfg!(windows) {
        return;
    }
    for line in [
        "ln -s sub/inner l2 && x > l2/w",
        "cd sub && ln -s inner up && x > up/w",
        "ln -s ../other l2 && x > w",
        "cp sub/f copy && x > copy/w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// Extracting an archive, a git checkout and a recursive copy may create
/// any symlinks below their destination, so paths there after them are
/// unknown.
#[test]
fn paths_after_a_command_that_may_create_symlinks_are_unknown() {
    let rows = [
        ("tar", "tar xf a.tar && rm -r up/../other"),
        ("tar -C", "tar -xzf a.tgz -C out && x > out/up/../w"),
        ("old style", "tar xzf a.tgz; x > w"),
        ("unzip", "unzip a.zip -d out && cp rc out/l/"),
        ("7z", "7z x a.7z -oout && x > out/l/w"),
        ("checkout", "git checkout feature && rm -r up/../other"),
        ("git -C", "git -C sub merge x && x > sub/up/w"),
        ("reset", "git reset --hard x && x > w"),
        ("stash", "git stash pop && x > w"),
        ("clone", "git clone u c && x > c/up/w"),
        ("worktree", "git worktree add ../wt && x > w"),
        ("cp -r", "cp -r sub copy && x > copy/w"),
        ("cp -a", "cp -a sub copy && rm -r copy/up/../other"),
        ("rsync", "rsync -a sub/ copy/ && x > copy/w"),
        // A loop may run the path again after the extraction.
        ("loop", "for f in a b; do x > w; tar xf a.tar; done"),
        ("function", "f() { x > w; }; tar xf a.tar; f"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for line in [
        // Only paths after the command are affected.
        "x > w && tar xf a.tar",
        "tar cf a.tar sub && x > w",
        "tar tf a.tar && x > w",
        "git status && x > w",
        "git log --oneline && x > w",
        "git reset HEAD~ && x > w",
        "rsync -a sub/ host:copy/ && x > w",
        "unzip a.zip -d out && x > /tmp/w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// On a real folder the link's own name doesn't exist yet when the scan
/// reads the line; the folder ask names where bash writes.
#[cfg(unix)]
#[test]
fn a_link_the_line_creates_is_followed_on_a_real_folder() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let workspace = project.parent().unwrap();
    for (id, line, written) in [
        (
            "S1",
            "cd sub && ln -s .. up && cd .. && x > sub/up/../w",
            "w",
        ),
        ("S3", "cd sub && ln -s .. up && x > up/../w", "w"),
        (
            "S5",
            "mkdir -p a/b && cd a/b && ln -s ../.. up && cd ../.. && x > a/b/up/../w",
            "w",
        ),
        ("outside", "ln -s ../other l2 && cp rc l2/", "other"),
        (
            "into a folder",
            "ln -s ../../other sub/l && x > sub/l/w",
            "other/w",
        ),
    ] {
        let asks = scan(line);
        let expected = workspace.join(written);
        let targets: Vec<_> = asks.iter().flat_map(|ask| ask.targets.iter()).collect();
        assert!(
            targets.iter().any(|target| target.path == expected),
            "{id} {line:?}: {asks:?}"
        );
        assert!(
            !unknown_cwd(&asks) && !unreadable(&asks),
            "{id} {line:?}: {asks:?}"
        );
    }
}

/// Moving a folder or a symlink moves the relative links in it.
#[cfg(unix)]
#[test]
fn paths_after_moving_a_folder_are_unknown() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let asks = scan("mv sub moved && x > moved/w");
    assert!(!reads_inside(&asks), "{asks:?}");
    let asks = scan("mv rc rc2 && x > w");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// Git Bash on Windows reads `/c/x` as `C:\x`, not as a folder `c` on the
/// working folder's drive.
#[cfg(windows)]
#[test]
fn git_bash_drive_paths_are_read_as_their_drive() {
    let project = std::path::Path::new(r"C:\aft-msys-fixture\project");
    let scan = |line: &str| super::scan::scan_with_project_root(line, project, project);
    for line in [
        "x > /c/aft-msys-fixture/project/w",
        "rm -r /C/aft-msys-fixture/project/sub",
        "cd /c/aft-msys-fixture/project/sub && x > w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
    for line in [
        "x > /c/aft-msys-fixture/other/w",
        // Git Bash puts `/aft-msys-fixture` under its own install folder.
        "x > /aft-msys-fixture/project/w",
    ] {
        let asks = scan(line);
        assert!(!reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

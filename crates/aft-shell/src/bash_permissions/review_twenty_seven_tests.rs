//! Links a line makes, read in the order bash runs them; where copies and
//! moves put things, read the way GNU, BSD and rsync read their words; and
//! names that any program outside the known readers may change.
//!
//! Each row that expects an ask was run with bash 5.2 (Linux, GNU tools)
//! or `/bin/bash` 3.2 (macOS, BSD tools) from a real `workspace/project`
//! laid out as below, and bash wrote or deleted something outside the
//! project. Before these tests the scan read each of them as understood
//! and inside.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::review_twenty_four_tests::{failures, reads_inside, unknown_cwd};
use super::PermissionAsk;

fn asks(asks: &[PermissionAsk]) -> bool {
    !reads_inside(asks)
}

/// A folder ask for `tail` (`workspace/other`) or a path below it.
fn asks_below(asks: &[PermissionAsk], tail: &str) -> bool {
    asks.iter()
        .filter(|ask| ask.kind == super::PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .any(|target| target.path.ancestors().any(|path| path.ends_with(tail)))
}

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks:
/// `sub/inner`, `s1`, `rc`, `lnk -> ../other`, `deep -> sub/inner`, `twin`
/// (with a `twin` next to `other` outside), `a/up -> ..` (inside from `a`),
/// `a/f -> ../w` (dangling), an empty `d`, and `workspace/other`.
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-27");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    for folder in ["sub/inner", "s1", "twin", "a", "d"] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
    }
    for folder in ["other", "twin"] {
        std::fs::create_dir_all(base.join("workspace").join(folder)).unwrap();
    }
    std::fs::write(project.join("rc"), "").unwrap();
    std::os::unix::fs::symlink("../other", project.join("lnk")).unwrap();
    std::os::unix::fs::symlink("sub/inner", project.join("deep")).unwrap();
    std::os::unix::fs::symlink("..", project.join("a/up")).unwrap();
    std::os::unix::fs::symlink("../w", project.join("a/f")).unwrap();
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

/// A path used before the command that replaces `lnk` runs through the
/// link on disk, `lnk -> ../other`.
#[test]
fn a_link_applies_only_from_the_command_that_makes_it() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("G1", "echo x > lnk/victim; ln -sfT sub lnk"),
        ("G13", "x > lnk/w; rm lnk && ln -sT sub lnk"),
        ("G23", "x > lnk/w; unlink lnk; ln -sT sub lnk"),
        ("G29", "x > lnk/w; ln -sf --no-target-directory sub lnk"),
        ("G29-abbreviated", "x > lnk/w; ln -sf --no-t sub lnk"),
        ("G46", "x > lnk/w; ln -sfT . lnk"),
        ("G31", "x > lnk/w; ln -sfn . lnk"),
        ("G32", "x > lnk/w; ln -sfh . lnk"),
        ("G34", "x > lnk/w; ln -sfn sub/.. lnk"),
        ("G35", "(cd lnk && x > w); ln -sfn . lnk"),
        ("G15", "x > lnk/w; cmake -E create_symlink sub lnk"),
        ("link", "x > lnk/w; rm lnk; link rc lnk"),
        ("cat", "cat lnk/x; ln -sfn . lnk"),
    ];
    let wrong = failures(&rows, &scan, |asks| asks_below(asks, "workspace/other"));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Bash removes `workspace/twin` through the link on disk.
    let rows = [
        ("G5", "rm -r lnk/../twin; ln -sfn sub lnk"),
        ("G33", "rm -r lnk/../twin; ln -sfn . lnk"),
    ];
    let wrong = failures(&rows, &scan, |asks| asks_below(asks, "workspace/twin"));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // The `cd` runs before the link changes: bash writes `workspace/other/w`.
    let asks = scan("cd lnk; x > w; cd ..; ln -sfn . lnk");
    assert!(asks_below(&asks, "workspace/other"), "{asks:?}");
    // A path after the command still runs through the new link.
    let asks = scan("ln -s ../other up2 && x > up2/w");
    assert!(asks_below(&asks, "workspace/other"), "{asks:?}");
}

/// Where the line can come back to a path after the link exists, or the
/// link may be made after a later path runs, the path is read both ways.
#[test]
fn a_link_made_out_of_order_is_read_with_and_without() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("G40", "x > lnk/w & ln -sfn . lnk; wait"),
        ("G41", "x > lnk/w | ln -sfn . lnk"),
        ("G38", "for i in 1 2; do x > lnk/w$i; ln -sfn . lnk; done"),
        ("loop-T", "for i in 1 2; do x > lnk/w; ln -sfT . lnk; done"),
        ("G39", "f() { ln -sfn . lnk; }; x > lnk/w; f"),
        ("job-after", "ln -sfn . lnk & x > lnk/w; wait"),
        ("stage-after", "ln -sfT . lnk | x > lnk/w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// GNU `cp`, `mv` and rsync read `-tDIR`, abbreviated long options and
/// options after operands; `a/up -> ..` then lands next to the project.
#[test]
fn copies_and_moves_read_every_way_the_tools_read_their_words() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("C1", "cp -Rt. a/. && rm -r up/other"),
        ("C4", "mv -t. a/up && rm -r up/other"),
        ("C5", "mv --target-directory=. a/up && rm -r up/other"),
        ("C6", "mv --target-dir=. a/up && rm -r up/other"),
        ("C7", "cp --no-d a/up up2 && rm -r up2/other"),
        ("C9", "cp --rec a/. . && rm -r up/other"),
        ("C10", "cp --arch a/. . && rm -r up/other"),
        ("C11", "cp -R a/. . -S bak && rm -r up/other"),
        ("C12", "rsync -a a/. . --exclude zz && rm -r up/other"),
        ("C13", "cp -R a/. . --suffix bak && rm -r up/other"),
        ("C14", "cp -dt. a/f && x > f"),
        ("C15", "mv -ft. a/f && x > f"),
        ("C22", "cp -at. a/f && x > f"),
        ("C23", "cp --no-deref a/f f2 && x > f2"),
        ("C24", "rsync -l a/f . --exclude zz && x > f"),
        ("rsync-t", "rsync -tl a/f . && x > f"),
        ("cp-s", "cp -s --target-dir=. a/up && rm -r up/other"),
        (
            "unknown-option",
            "cp --no-such-option -R a/. . && rm -r up/other",
        ),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Plain copies of files make no links.
    for line in ["cp rc sub/ && x > sub/w", "cp -t sub rc && x > sub/w"] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// A copy's own operands are read before it makes anything, also when
/// where it copies to can't be told. A destination the scan can't spell
/// out may be anywhere, so that copy also asks for the exact command; with
/// a known destination nothing is unknown.
#[test]
fn a_copy_reads_its_sources_before_its_own_links() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let asks = scan("w=sub; cp -R lnk/. $w/copy/");
    assert!(asks_below(&asks, "workspace/other"), "{asks:?}");
    assert!(unknown_cwd(&asks), "{asks:?}");
    let asks = scan("cp -R lnk/. sub/copy/");
    assert!(asks_below(&asks, "workspace/other"), "{asks:?}");
    assert!(!unknown_cwd(&asks), "{asks:?}");
}

/// Only programs known not to create, remove, rename or link names leave
/// the names a later `cd` or `ln` relies on as they are on disk.
#[test]
fn any_program_outside_the_readers_may_change_names() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("H1", "rename sub sub2 sub && ln -s ../other sub && x > sub/w"),
        ("H2", "zip -qrm z.zip sub && ln -s ../other sub && x > sub/w"),
        ("H3", "trash sub && ln -s ../other sub && x > sub/w"),
        ("H4", "zip -qrm z.zip twin && cd lnk/../twin && x > w"),
        ("H5", "ln -s .. a/z && rename a/z up a/z && rm -r up/other"),
        (
            "H6",
            "patch -p1 <<'EOF'\ndiff --git a/up b/up\nnew file mode 120000\n--- /dev/null\n+++ b/up\n@@ -0,0 +1 @@\n+..\n\\ No newline at end of file\nEOF\nrm -r up/other",
        ),
        ("H7", "rename.ul sub sub2 sub && ln -s ../other sub && x > sub/w"),
        ("H8", "zip -qrm z.zip d && ln -s ../w d && x > d"),
        ("H9", "ln -s .. a/z && rename.ul a/z up a/z && rm -r up/other"),
        ("H11", "gio trash sub && ln -s ../other sub && x > sub/w"),
        ("H12", "gio trash twin && cd lnk/../twin && x > w"),
        ("H13", "rename.ul twin t2 twin && cd lnk/../twin && x > w"),
        ("H15", "trash twin && cd lnk/../twin && x > w"),
        ("H16", "trash sub; ln -s ../other sub; x > sub/w"),
        ("git-apply", "git apply x.diff && rm -r up/other"),
        ("make", "make clean && cd lnk/../twin && x > w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A reader leaves `twin` where it is: bash enters the project's `twin`.
    for line in [
        "cat rc && cd lnk/../twin && x > w",
        "grep -q x rc; cd lnk/../twin && x > w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

#[test]
fn copy_options_read_gnu_bsd_and_rsync_words() {
    use super::copy_options::{long_option, readings};
    let words = |line: &str| -> Vec<Option<String>> {
        line.split(' ').map(|word| Some(word.to_owned())).collect()
    };
    let destinations = |program: &str, line: &str| -> Vec<String> {
        readings(program, &words(line))
            .unwrap()
            .iter()
            .filter_map(|reading| reading.split())
            .filter_map(|(destination, _)| destination.clone())
            .collect()
    };
    assert_eq!(destinations("cp", "-Rt. a/."), ["."]);
    assert_eq!(destinations("cp", "-R a/. . -S bak"), [".", "bak"]);
    assert_eq!(destinations("mv", "--target-dir=. a/up"), ["."]);
    assert_eq!(destinations("rsync", "-a a/. . --exclude zz"), [".", "zz"]);
    assert_eq!(destinations("rsync", "-t a b"), ["b"]);
    assert_eq!(long_option("cp", "rec"), Some("recursive"));
    assert_eq!(long_option("cp", "no-d"), Some("no-dereference"));
    // `--no-` begins four `cp` options.
    assert_eq!(long_option("cp", "no-"), None);
    assert_eq!(long_option("ln", "no-t"), Some("no-target-directory"));
    // rsync's full option set differs between versions; only exact names.
    assert_eq!(long_option("rsync", "exc"), None);
    assert!(readings("cp", &words("--no-such-option a b")).is_none());
}

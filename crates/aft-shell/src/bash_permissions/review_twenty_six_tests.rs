//! Readings that depend on what the line does to its folders first, paths
//! inside option words, copied and hard-linked symlinks, commands that run
//! later than written, POSIX bracket classes, link makers outside the
//! model, and macOS bash 3.2's `cd` with two operands.
//!
//! Each row that expects an ask was run with bash 5.2 (Linux, GNU tools)
//! or `/bin/bash` 3.2 (macOS, BSD tools) from a real `workspace/project`
//! laid out as below, and bash wrote or deleted something outside the
//! project. Before these tests the scan read each of them as understood
//! and inside.

#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::glob_matches::with_frozen_clock;
use super::redirect_args_tests::scan;
#[cfg(unix)]
use super::redirect_args_tests::unreadable;
use super::review_twenty_four_tests::{failures, reads_inside};
#[cfg(unix)]
use super::review_twenty_four_tests::{reports, unknown_cwd};
#[cfg(unix)]
use super::PermissionAsk;

fn asks(asks: &[super::PermissionAsk]) -> bool {
    !reads_inside(asks)
}

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks:
/// `sub/inner`, `s1`, `rc`, `lnk -> ../other`, `deep -> sub/inner`, `twin`
/// (with a `twin` next to `other` outside), `a/up -> ..` (inside from `a`),
/// `a/f -> ../w` (dangling), an empty `d`, and `workspace/other`.
#[cfg(unix)]
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-26");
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

#[cfg(unix)]
fn scan_in(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line| super::scan::scan_with_project_root(line, project, project)
}

/// Bash enters a logical `cd` target only when it can; when the line
/// removed or renamed it first, bash falls back to the operand as written,
/// which the kernel reads through `lnk -> ../other`.
#[cfg(unix)]
#[test]
fn a_logical_cd_target_the_line_changes_first_is_unknown() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("K21", "rm -r twin && cd lnk/../twin && x > w"),
        ("K22", "mv twin t2 && cd lnk/../twin && x > w"),
        ("K43", "rm -r twin; cd lnk/../twin || exit; x > w"),
        ("chmod", "chmod 000 twin; cd lnk/../twin && x > w"),
        ("pushd", "rm -r twin && pushd lnk/../twin && x > w"),
        (
            "job",
            "{ sleep 1; cd lnk/../twin && x > w; } & rm -r twin; wait",
        ),
        (
            "loop",
            "for i in 1 2; do cd lnk/../twin && x > w; rm -r twin; done",
        ),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Nothing touches `twin` first: bash enters the project's `twin`.
    for line in [
        "cd lnk/../twin; x > w",
        "cd lnk/.. && x > w",
        "rm -r s1 && cd lnk/../twin && x > w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// Bash 5 refuses `cd a b`; macOS's `/bin/bash` 3.2 enters `a`.
#[test]
fn cd_with_two_operands_may_enter_the_first() {
    let rows = [
        ("M1", "cd .. x; rm -r other"),
        ("M2", "cd .. sub && rm -r other"),
        ("K28", "cd sub extra; rm -r ../other"),
        // Bash 3.2 reads a late option as an operand and ignores it.
        ("operands", "cd .. sub; x > w"),
        ("option-after", "cd .. -L; x > w"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let asks = scan("cd sub extra && x > w");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// GNU tools take the target folder inside the option word too.
#[test]
fn paths_inside_option_words_are_checked() {
    let rows = [
        ("D21", "cp --target-directory=../other rc"),
        ("D22", "cp -t../other rc"),
        ("D23", "mv -t../other rc"),
        ("D24", "cp -rt../other rc"),
        ("D25", "mv --target-directory=../other rc"),
        ("D27", "cp --target-dir=../other rc"),
        ("D28", "cp --t=../other rc"),
        ("D29", "cp rc --target-directory=../other"),
        ("D30", "cp -t\"../other\" rc"),
        ("D31", "mv --target=../other rc"),
        ("D32", "cp -t$'..'/other rc"),
        ("D33", "cp -vt../other rc"),
        ("install", "install -t../other rc"),
        ("install operand", "install rc ../other/rc"),
        ("touch -r", "touch -r../other/f rc"),
        ("ln -t", "ln -s -t../other ../rc"),
        ("ln place", "ln -s rc ../other/l"),
        ("hard ln", "ln ../other/f g"),
        ("link", "link ../other/f g"),
        ("quoted option", "cp \"-t$HOME\" rc"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for line in [
        "cp -t sub rc",
        "cp -tsub rc",
        "cp -S.bak rc sub/",
        "touch -t202401010000 rc",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
    // A symbolic link's target is only text; the link is inside. On Windows
    // the lexical project `/workspace/project` has no drive, so the scan
    // can't follow a link the line makes and every later path is unknown.
    #[cfg(unix)]
    for line in ["ln -s ../shared/lib lib", "ln -s -t sub ../../x"] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// Where `ln` puts a link depends on whether its last operand is a folder
/// when it runs, which an earlier command can change; and two links made
/// at one place leave which one is there unknown.
#[cfg(unix)]
#[test]
fn link_placement_the_line_changes_first_is_unknown() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let absolute = format!(
        "mkdir d2 && ln -s {}/sub d2 && x > d2/sub/../../w",
        project.display()
    );
    let rows = [
        ("S21", "rm -r sub && ln -s ../other sub && x > sub/w"),
        ("S22", "rmdir d && ln -s ../other d && x > d/w"),
        ("S23", "mv d d2 && ln -s ../other d && x > d/w"),
        ("S24", "ln -s sub d2 && ln -s ../../w d2 && x > sub/w"),
        (
            "S27",
            "ln -s sub d2 && rm d2 && ln -s ../other d2 && x > d2/w",
        ),
        ("S28", "ln -sfn sub d2 && ln -sfn ../other d2 && x > d2/w"),
        ("S29", "ln -sf sub d2; ln -sfT ../other d2; x > d2/w"),
        (
            "S30",
            "ln -s sub d2 && unlink d2 && ln -s ../other d2 && x > d2/w",
        ),
        (
            "S31",
            "ln -s sub d2 && mv d2 d3 && ln -s ../other d2 && x > d2/w",
        ),
        ("loop", "for i in 1 2; do ln -s ../other d2; done; x > d2/w"),
        ("mkdir", absolute.as_str()),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // An earlier command that doesn't touch the name changes nothing.
    let asks = scan("mkdir -p e/f && ln -s ../other l2 && x > w");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// A copied, moved or hard-linked relative symlink reads its target from
/// its new folder.
#[cfg(unix)]
#[test]
fn copied_and_hard_linked_symlinks_are_unknown() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("H1", "cp -P a/up up2 && rm -r up2/other"),
        ("H2", "cp -d a/up up2 && rm -r up2/other"),
        ("H3", "cp --no-dereference a/up up2 && rm -r up2/other"),
        ("H4", "ln a/up up2 && rm -r up2/other"),
        ("H5", "ln -P a/up up2 && rm -r up2/other"),
        ("H6", "mv a/up up2 && rm -r up2/other"),
        ("H7", "cp -a a/f f2 && x > f2"),
        ("H8", "mv a/f f2 && x > f2"),
        ("H9", "cp -P a/f f2 && x > f2"),
        ("H10", "rsync -l a/f f2 && x > f2"),
        ("H11", "cp -R a/up up2 && rm -r up2/other"),
        ("H12", "cp -P a/up . && rm -r up/other"),
        ("H13", "cp -P a/f . && x > f"),
        ("H14", "ln -P a/f g && x > g"),
        ("H15", "mv a/f . && x > f"),
        ("H16", "cp -a a/f . && x > f"),
        ("H17", "cp -pP a/f f2 && x > f2"),
        ("H18", "cp -a a/f f2 && x >> f2"),
        ("H19", "mv a/f s1 && x > s1/f"),
        ("X11", "link a/up up2 && rm -r up2/other"),
        ("moved link", "ln -s .. up && mv up up2 && rm -r up2/other"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for line in [
        "cp -P rc rc2 && x > rc2",
        "cp -r sub copy && x > copy",
        "ln rc rc2 && x > rc2",
        "mv rc rc2 && x > rc2",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line:?}: {asks:?}");
    }
}

/// A job started with `&`, or an earlier pipeline stage, runs its paths
/// after a later extraction or copy has started.
#[cfg(unix)]
#[test]
fn paths_that_run_after_a_later_link_maker_are_unknown() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        (
            "X31",
            "tar cf t.tar -C a up; { sleep 1; rm -r up/other; } & tar xf t.tar; wait",
        ),
        (
            "X32",
            "tar cf t.tar -C a up; (sleep 1; rm -r up/other) | tar xf t.tar",
        ),
        ("X35", "{ sleep 1; rm -r up2/other; } & mv a/up up2; wait"),
        ("X36", "{ sleep 1; x > f2; } & cp -a a/f f2; wait"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Written and run before the extraction: unchanged.
    let asks = scan("x > w; tar xf t.tar");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// A bracket expression ends at the `]` after a class such as
/// `[:alpha:]`, not at the class's own `]`.
#[cfg(unix)]
#[test]
fn posix_bracket_classes_match_like_bash() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("W41", "rm -r .[[:punct:]]/other"),
        ("W42", "cp rc [[:alpha:]]nk/"),
        ("W43", "rm -r .[[=.=]]/other"),
        ("negated", "cp rc [![:digit:]]nk/"),
        ("bracket first", "cp rc []l]nk/"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `git mv` and `cmake -E create_symlink` make links too.
#[cfg(unix)]
#[test]
fn link_makers_outside_ln_are_read() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        (
            "R2",
            "git init -q && git add a/up && git mv a/up up && rm -r up/other",
        ),
        ("R5", "cmake -E create_symlink .. up && rm -r up/other"),
        (
            "hardlink",
            "cmake -E create_hardlink a/up up && rm -r up/other",
        ),
        ("copy", "cmake -E copy_directory a b && x > w"),
        ("cpio", "cpio -i < a.cpio && x > w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let asks = scan("cmake -E create_symlink rc l2 && x > l2");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// macOS looks names up in any letter case, so `Up` and `up` are one link.
#[cfg(target_os = "macos")]
#[test]
fn created_links_match_names_in_any_case_on_macos() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("S25", "ln -s .. Up && rm -r up/other"),
        ("M6", "ln -s .. UP2 && x > up2/../w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The listing budget is shared by every pattern of one scan: past it, the
/// remaining patterns are unknown instead of listed one by one.
#[cfg(unix)]
#[test]
fn pattern_listing_has_one_budget_per_scan() {
    let (_temp, project) = layout();
    let many = project.join("many");
    std::fs::create_dir_all(&many).unwrap();
    for index in 0..4_000 {
        std::fs::write(many.join(format!("f{}-{index}", index % 10)), "").unwrap();
    }
    with_frozen_clock(|| {
        let scan = scan_in(&project);
        // Each distinct pattern costs one directory open and 4,000 entries.
        // Nine fit in a scan's 40,000; the tenth makes the directory unknown.
        let words: Vec<String> = (0..10).map(|index| format!("many/f{index}*")).collect();
        let asks = scan(&format!("cat {}", words[..9].join(" ")));
        assert!(reads_inside(&asks), "{asks:?}");
        let asks = scan(&format!("cat {}", words.join(" ")));
        assert!(unknown_cwd(&asks), "{asks:?}");

        // A new scan gets a fresh budget and lists repeated patterns once.
        let asks = scan(&format!("cat {}", vec!["many/f0*"; 100].join(" ")));
        assert!(reads_inside(&asks), "{asks:?}");
        assert!(!unreadable(&asks) && !reports(&asks, "other"), "{asks:?}");
    });
}

/// Git Bash folds `..` against its own root before it reads a drive.
#[cfg(windows)]
#[test]
fn git_bash_folds_dot_dot_before_the_drive() {
    let project = std::path::Path::new(r"C:\aft-msys-fixture\project");
    let scan = |line: &str| super::scan::scan_with_project_root(line, project, project);
    let rows = [
        ("N1", "x > /c/../aft-msys-fixture/project/w"),
        ("N12", "rm -r /c/../aft-msys-fixture/project/sub"),
        ("N2", "cd /c && cd .. && x > aft-msys-fixture/project/w"),
        ("N11", "cd /c/.. && x > aft-msys-fixture/project/w"),
        ("N13", "cd /tmp/.. && x > w"),
    ];
    let wrong = failures(&rows, scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let asks = scan("x > /c/aft-msys-fixture/project/sub/../w");
    assert!(reads_inside(&asks), "{asks:?}");
}

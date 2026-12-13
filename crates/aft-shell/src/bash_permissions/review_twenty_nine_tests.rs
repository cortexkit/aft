//! Moves of a folder the line creates and fills with links, folders a tool
//! writes into through an option, and links made by interpreter code given
//! on the command line.
//!
//! Each row that expects an ask was run with bash 5.2 (Linux, GNU tools)
//! and `/bin/bash` 3.2 (macOS, BSD tools) from a real `workspace/project`,
//! and bash wrote or deleted something in `workspace/other`. Before these
//! tests the scan read each of them as understood and inside.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::review_twenty_four_tests::{failures, reads_inside, unknown_cwd};
use super::{PermissionAsk, PermissionKind};

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks:
/// `sub/inner`, `rc`, `a/up -> ..` (inside from `a`), and
/// `workspace/other`.
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-29");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    for folder in ["sub/inner", "a"] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
    }
    std::fs::create_dir_all(base.join("workspace/other")).unwrap();
    std::fs::write(project.join("rc"), "").unwrap();
    std::os::unix::fs::symlink("..", project.join("a/up")).unwrap();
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

/// Whether a folder ask names `workspace/other` or a place below it.
fn asks_for_other(project: &Path) -> impl Fn(&[PermissionAsk]) -> bool + '_ {
    let other = project.parent().unwrap().join("other");
    move |asks| {
        asks.iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .flat_map(|ask| ask.targets.iter())
            .any(|target| target.path.starts_with(&other))
    }
}

/// A folder the line creates holds a link the line made in it; after the
/// move the link's relative target reads from the new place.
#[test]
fn moving_a_folder_that_holds_links_the_line_made_asks() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        (
            "R1",
            "mkdir -p x/y && ln -s ../.. x/y/up && mv x/y . && rm -r y/up/other",
        ),
        (
            "R2",
            "mkdir -p sub/x && ln -s ../.. sub/x/up && mv sub/x . && rm -r x/up/other",
        ),
        (
            "deeper",
            "mkdir -p n/x/y && ln -s ../../.. n/x/y/up && mv n/x . && rm -r x/y/up/other",
        ),
        (
            "region",
            "mkdir -p x && cp -R sub x/ && mv x n && rm -r n/sub/up/other",
        ),
    ];
    let wrong = failures(&rows, &scan, unknown_cwd);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Without a link in the moved folder nothing leads elsewhere.
    let controls = [
        ("empty", "mkdir -p sub/x && mv sub/x . && rm -r x/other"),
        ("file", "touch f && mv f g && cat g"),
    ];
    let wrong = failures(&controls, &scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `tar -C`, `git -C`, `git --work-tree`, `git clone` and the like write
/// into the folder their option or operand names.
#[test]
fn folders_named_by_options_are_write_targets() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("A9", "tar -xf a.tar -C ../other"),
        ("A10", "tar -xf a.tar --directory=../other"),
        ("attached", "tar -xf a.tar -C../other"),
        ("bundle", "tar -xvC ../other -f a.tar"),
        ("old-style", "tar xCf ../other a.tar"),
        ("abbreviated", "tar -xf a.tar --direc ../other"),
        ("cumulative", "tar -xf a.tar -C sub -C ../../other"),
        ("G10", "git --work-tree=../other checkout -- f1"),
        ("G11", "git --work-tree ../other reset -q --hard"),
        ("G13", "git -C ../other init -q"),
        ("G14", "git worktree add -q ../other/wt"),
        ("G15", "git clone -q . ../other/c"),
        ("G16", "git checkout-index -a -f --prefix=../other/"),
        ("G17", "git archive HEAD | tar -x -C ../other"),
        ("git-dir", "git --git-dir=../other/.git commit -m x"),
        (
            "git-C-relative",
            "git -C sub --work-tree=../../other checkout .",
        ),
        ("init", "git init -q ../other/r"),
        ("separate", "git clone --separate-git-dir ../other/g . c"),
        ("archive", "git archive -o ../other/a.tar HEAD"),
        ("unzip", "unzip -q a.zip -d ../other"),
        ("make", "make -C ../other"),
        ("make-long", "make --directory=../other all"),
        ("ninja", "ninja -C ../other"),
        ("cmake", "cmake -S . -B ../other/build"),
        ("cmake-build", "cmake --build ../other/build"),
        ("npm", "npm --prefix ../other install"),
        ("pnpm", "pnpm -C ../other install"),
        ("yarn", "yarn --cwd ../other add x"),
        ("bun", "bun build x.ts --outdir ../other"),
        ("cargo", "cargo build --target-dir ../other/t"),
        (
            "cargo-manifest",
            "cargo build --manifest-path=../other/Cargo.toml",
        ),
        ("go", "go build -o ../other/bin ./..."),
        ("pip", "pip install -t ../other x"),
    ];
    // Some of these lines are already unreadable for other reasons (a
    // long option the scan doesn't know, a tool that runs scripts), which
    // asks as well.
    let outside = asks_for_other(&project);
    let wrong = failures(&rows, &scan, |asks| {
        outside(asks) || asks.iter().any(|ask| ask.unreadable)
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A value with an expansion can't be placed.
    let unknown = [
        ("tar", "tar -xf a.tar -C \"$D\""),
        ("tar-attached", "tar -xf a.tar --directory=\"$D\""),
        ("git", "git -C \"$D\" commit -m x"),
    ];
    let wrong = failures(&unknown, &scan, unknown_cwd);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // `git clone`, `make` and an attached `tar -C` with an expansion are
    // already unreadable, which asks too.
    let lenient = [
        ("clone", "git clone -q . \"$D\""),
        ("make", "make -C\"$D\""),
        ("tar-short", "tar -xf a.tar -C\"$D\""),
    ];
    let wrong = failures(&lenient, &scan, |asks| {
        unknown_cwd(asks) || asks.iter().any(|ask| ask.unreadable)
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Folders inside the project, readers, and values that aren't folders.
    let controls = [
        ("inside", "tar -xf a.tar -C sub"),
        ("archive-name", "tar -cf a.tar -C sub ."),
        ("reader", "git -C ../other log --oneline"),
        ("branch-list", "git -C ../other branch --list 'x*'"),
        ("status", "git --work-tree=../other status"),
        ("clone-url", "git clone https://example.com/x.git"),
        (
            "clone-branch",
            "git clone -b main https://example.com/x.git dest",
        ),
        ("jobs", "make -j$(nproc) all"),
        ("cmake-define", "cmake -DX_B=../other -S . -B build"),
        ("cargo-run", "cargo run -- --target-dir ../other"),
        ("version", "git --version"),
        (
            "commit-ish",
            "git worktree add -q -b topic sub/wt ../other/x",
        ),
    ];
    let wrong = failures(&controls, &scan, |asks| {
        !asks_for_other(&project)(asks) && !unknown_cwd(asks)
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Interpreter code given on the command line can make links anywhere, so
/// the paths after it can't be placed.
#[test]
fn interpreter_code_on_the_command_line_may_make_links() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        (
            "S27",
            "rm -r up/other \"$(python3 -c 'import os; os.symlink(\"..\",\"up\")')\" ",
        ),
        (
            "S28",
            "rm -r up/other \"$(perl -e 'symlink(\"..\",\"up\")')\" ",
        ),
        (
            "S29",
            "python3 -c 'import os; os.symlink(\"..\",\"up\")'; rm -r up/other",
        ),
        ("S30", "perl -e 'symlink(\"..\",\"up\")'; rm -r up/other"),
        (
            "ruby",
            "ruby -e 'File.symlink(\"..\",\"up\")' && rm -r up/other",
        ),
        (
            "node",
            "node -e 'require(\"fs\").symlinkSync(\"..\",\"up\")' && rm -r up/other",
        ),
        (
            "loop",
            "for i in 1 2; do rm -r up/other; python3 -c 'x'; done",
        ),
    ];
    let wrong = failures(&rows, &scan, unknown_cwd);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Paths before the code runs, and interpreters running a script or a
    // module, keep their reading.
    let controls = [
        ("before", "rm -r up/other; python3 -c 'print(1)'"),
        ("module", "python3 -m json.tool rc && rm -r up/other"),
        ("check", "node --check rc && rm -r up/other"),
    ];
    let wrong = failures(&controls, &scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

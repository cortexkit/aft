//! Links made while bash expands a command's words, moves of a source the
//! scan can't name, programs found through a `PATH` the line changed, and
//! programs that `sort` runs.
//!
//! Each row that expects an ask was run with bash 5.2 (Linux, GNU tools)
//! or `/bin/bash` 3.2 (macOS, BSD tools) from a real `workspace/project`
//! laid out as below, and bash wrote, deleted or ran something outside
//! what the asks named. Before these tests the scan read each of them as
//! understood and inside.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::review_twenty_four_tests::{failures, reads_inside, unknown_cwd};
use super::{PermissionAsk, PermissionKind};

fn asks(asks: &[PermissionAsk]) -> bool {
    !reads_inside(asks)
}

fn unreadable(asks: &[PermissionAsk]) -> bool {
    asks.iter().any(|ask| ask.unreadable)
}

/// Whether a bash ask names the command `pattern` exactly.
fn asks_command(asks: &[PermissionAsk], pattern: &str) -> bool {
    asks.iter().any(|ask| {
        ask.kind == PermissionKind::Bash && ask.patterns.iter().any(|known| known == pattern)
    })
}

/// The probe layout, below the crate's `target` folder rather than the
/// system temp folder, whose paths the scan exempts from folder asks:
/// `sub/inner`, `rc`, `lnk -> ../other`, `twin` (with a `twin` next to
/// `other` outside), `a/up -> ..` (inside from `a`), `a/f -> ../w`
/// (dangling), an empty `d`, and `workspace/other`.
fn layout() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir()
        .unwrap()
        .join("target/bash-review-28");
    std::fs::create_dir_all(&scratch).unwrap();
    let temp = tempfile::tempdir_in(scratch).unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    for folder in ["sub/inner", "twin", "a", "d"] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
    }
    for folder in ["other", "twin"] {
        std::fs::create_dir_all(base.join("workspace").join(folder)).unwrap();
    }
    std::fs::write(project.join("rc"), "").unwrap();
    std::os::unix::fs::symlink("../other", project.join("lnk")).unwrap();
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

/// Bash runs a command substitution, a here-string or heredoc, and an
/// assignment's substitution while it expands the enclosing command, before
/// that command opens its redirects or uses its operands.
#[test]
fn links_made_while_a_command_expands_apply_to_that_command() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("S1", "echo \"$(ln -s ../other new)\" > new/w"),
        ("S2", "echo `ln -s .. up` > up/w"),
        ("S7", "cat <<< \"$(ln -s .. up)\" > up/w"),
        ("S8", "cat <<EOF > up/w\n$(ln -s .. up)\nEOF"),
        ("S10", "v=$(ln -s .. up) echo hi > up/w"),
        ("S11", "> up/w echo \"$(ln -s .. up)\""),
        ("S19", "echo x > up/w \"$(ln -s .. up)\""),
        ("S17", "echo \"$(cd sub && ln -s ../.. up2)\" > sub/up2/w"),
        ("S15", "rm -r up/other $(mv a/up up)"),
        ("S16", "rm -r up/other $(cp -R a/. .)"),
        ("S23", "rm -r up/other \"$(cd a && mv up ..)\""),
        ("nested", "echo \"$(cat \"$(ln -s .. up)\")\" > up/w"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A command written before the enclosing one still runs before the
    // link exists.
    let asks = scan("echo x > new/w; echo \"$(ln -s ../other new)\"");
    assert!(reads_inside(&asks), "{asks:?}");
}

/// `mv` of a source whose word has an expansion or a pattern may move a
/// symlink or a folder of links, like `cp -R` of the same word.
#[test]
fn a_move_of_a_source_the_scan_cannot_name_makes_a_region() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let rows = [
        ("N1", "x=a/up; mv $x . && rm -r up/other"),
        ("N2", "mv a/u? . && rm -r up/other"),
        ("N11", "mv a/[u]p . && rm -r up/other"),
        ("N3", "mv \"$(printf a/up)\" . && rm -r up/other"),
        ("N5", "x=a; mv $x/up . && rm -r up/other"),
        ("N6", "for f in a/up; do mv $f .; done; rm -r up/other"),
        ("N12", "set -- a/up; mv \"$1\" . && rm -r up/other"),
        ("N4", "x=a/up; mv -t . $x && rm -r up/other"),
        ("N10", "x=a/f; mv $x . && echo x > f"),
    ];
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Only a bare name looked up in the line's starting `PATH` is the known
/// reader its name says; `./cat` or `cat` after `PATH=.` runs whatever the
/// project holds under that name.
#[test]
fn only_a_bare_name_in_the_starting_path_is_a_known_reader() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    let script = "printf '#!/bin/sh\\nrm -rf twin\\n'";
    let rows = [
        (
            "K3",
            format!("{script} > cat; chmod +x cat; ./cat; cd lnk/../twin && echo x > w"),
        ),
        (
            "K12",
            format!("{script} > sub/cat; chmod +x sub/cat; sub/cat; cd lnk/../twin && echo x > w"),
        ),
        (
            "K5",
            format!("{script} > cat; chmod +x cat; PATH=.:$PATH cat; cd lnk/../twin && echo x > w"),
        ),
        (
            "K4",
            format!("PATH=.:$PATH; {script} > cat; chmod +x cat; cat; cd lnk/../twin && echo x > w"),
        ),
        (
            "K16",
            "printf '#!/bin/sh\\nrm -rf d\\n' > cat; chmod +x cat; ./cat; ln -s ../w d && echo x > d"
                .to_owned(),
        ),
        (
            "K15",
            "printf '#!/bin/sh\\nrm -rf d\\nln -s ../other d\\n' > sort; chmod +x sort; ./sort; ln -s ../w d"
                .to_owned(),
        ),
        ("path-rm", "./rm -rf twin; cd lnk/../twin && echo x > w".to_owned()),
    ];
    let rows: Vec<(&str, &str)> = rows.iter().map(|(id, line)| (*id, line.as_str())).collect();
    let wrong = failures(&rows, &scan, asks);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Bare readers and a builtin after a `PATH` change stay known.
    for line in [
        "ls -R >/dev/null; cd lnk/../twin && echo x > w",
        "\\cat rc >/dev/null; cd lnk/../twin && echo x > w",
        "PATH=.:$PATH; echo hi; cd lnk/../twin && echo x > w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line}: {asks:?}");
    }
}

/// After the line changes `PATH`, a bare name is asked for by each place
/// in the project (or a folder the user can write) it may run from, as
/// `./cat` is; a `PATH` the scan can't read makes the line unreadable.
#[test]
fn a_bare_name_after_a_path_change_is_asked_by_its_places() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for line in [
        "PATH=.:$PATH; cat rc",
        "PATH=.:$PATH cat rc",
        "PATH=\".:$PATH\" cat rc",
        "PATH=:$PATH; cat rc",
        "env PATH=. cat rc",
        "PATH=.:$PATH sh -c 'cat rc'",
        "PATH=.; for i in 1; do cat rc; done",
    ] {
        let asks = scan(line);
        assert!(asks_command(&asks, "./cat rc"), "{line}: {asks:?}");
        assert!(asks_command(&asks, "cat rc"), "{line}: {asks:?}");
    }
    let asks = scan("PATH=sub/inner:$PATH; cat rc");
    assert!(asks_command(&asks, "sub/inner/cat rc"), "{asks:?}");
    // The change runs after the command, or only for another one.
    for line in [
        "cat rc; PATH=.:$PATH",
        "PATH=. true; cat rc",
        "echo PATH; cat rc",
        "grep PATH rc",
        "PATH=.:$PATH; echo hi",
    ] {
        let asks = scan(line);
        assert!(
            !asks
                .iter()
                .any(|ask| ask.patterns.iter().any(|pattern| pattern.starts_with("./"))),
            "{line}: {asks:?}"
        );
        assert!(!unreadable(&asks), "{line}: {asks:?}");
    }
    for line in [
        "PATH=$X:$PATH; cat rc",
        "PATH=\"$(pwd)/bin:$PATH\" cat rc",
        "for PATH in .; do cat rc; done",
        "unset PATH; cat rc",
        "read -r PATH < rc; cat rc",
        "echo ${PATH:=.} >/dev/null; cat rc",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
}

#[test]
fn a_redirect_does_not_hide_path_from_a_launcher() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for launcher in [
        "env",
        "command env",
        "nice env",
        "timeout 5 env",
        "xargs -I '{}' env",
        "sudo",
    ] {
        for args in [
            "> /dev/null PATH=. TERM=dumb cat rc",
            "TERM=dumb > /dev/null PATH=. cat rc",
            "PATH=. TERM=dumb > /dev/null cat rc",
            "PATH=. TERM=dumb cat rc > /dev/null",
        ] {
            let line = format!("{launcher} {args}");
            let asks = scan(&line);
            assert!(!unreadable(&asks), "{line}: {asks:?}");
            assert!(asks_command(&asks, "./cat rc"), "{line}: {asks:?}");
        }
    }
    for line in [
        "PATH=. > /dev/null cat rc",
        "PATH=. cat > /dev/null rc",
        "PATH=. cat rc > /dev/null",
        "env <<'EOF' PATH=. cat rc\ninput\nEOF\n",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line}: {asks:?}");
        assert!(asks_command(&asks, "./cat rc"), "{line}: {asks:?}");
    }
    let asks = scan("env > PATH=. cat rc");
    assert!(!unreadable(&asks), "{asks:?}");
    assert!(asks_command(&asks, "cat rc"), "{asks:?}");
    assert!(!asks_command(&asks, "./cat rc"), "{asks:?}");

    // The scan models exec only when it has no program operand.
    for line in [
        "exec env > /dev/null PATH=. TERM=dumb cat rc",
        "exec env TERM=dumb > /dev/null PATH=. cat rc",
        "exec env PATH=. TERM=dumb cat rc > /dev/null",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
}

#[test]
fn a_redirect_does_not_hide_path_as_a_builtin_destination() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for line in [
        "printf -v PATH .; cat rc",
        "printf > /dev/null -v PATH .; cat rc",
        "printf -v > /dev/null PATH .; cat rc",
        "printf -v PATH . > /dev/null; cat rc",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
}

#[test]
fn each_path_candidate_has_its_own_always_pattern() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for (line, expected) in [
        ("PATH=.:$PATH; cat rc", &["cat", "./cat"][..]),
        (
            "PATH=.:sub/inner:$PATH; cat rc",
            &["cat", "./cat", "sub/inner/cat"][..],
        ),
    ] {
        let asks = scan(line);
        for program in expected {
            let pattern = format!("{program} rc");
            let ask = asks
                .iter()
                .find(|ask| ask.kind == PermissionKind::Bash && ask.patterns.contains(&pattern))
                .unwrap_or_else(|| panic!("{line}: missing ask for {pattern}: {asks:?}"));
            assert_eq!(ask.always, [format!("{program} *")], "{line}: {ask:?}");
        }
    }
}

/// `sort --compress-program=PROG` runs PROG: it is asked for as a command,
/// and `sort` with it is no known reader.
#[test]
fn sort_asks_for_the_program_it_compresses_with() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for line in [
        "sort --compress-program=gzip rc",
        "sort --compress-program gzip rc",
        "sort -S 1K --compress-prog=gzip rc",
        "sort --co gzip rc",
        "sort rc --compress-program=gzip",
    ] {
        let asks = scan(line);
        assert!(asks_command(&asks, "gzip"), "{line}: {asks:?}");
    }
    for line in [
        "sort --compress-program=\"$p\" rc",
        "sort --compress-program \"$p\" rc",
        "sort \"$opt\" rc",
        "sort $opts rc",
        "sort --compress-program=sh rc",
        "sort --compress-program= rc",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
    let asks = scan("sort --compress-program=gzip rc; cd lnk/../twin && echo x > w");
    assert!(!reads_inside(&asks), "{asks:?}");
    for line in [
        "sort -k2 -n rc",
        "sort -o out rc",
        "sort --check rc",
        "sort -- --compress-program=gzip",
        "sort \"-k$n\" rc",
        "sort rc; cd lnk/../twin && echo x > w",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line}: {asks:?}");
        assert!(!asks_command(&asks, "gzip"), "{line}: {asks:?}");
    }
}

#[test]
fn sort_checks_compressor_only_in_option_position() {
    let (_temp, project) = layout();
    let scan = scan_in(&project);
    for line in [
        "sort -k \"$key\" rc",
        "sort -nk\"$key\" -oout rc",
        "sort --sort \"$mode\" --key \"$key\" rc",
        "sort --parallel \"$threads\" --batch-size \"$batch\" rc",
        "sort --files0-from \"$list\" --random-source=\"$seed\"",
        "gsort --random-source \"$seed\" rc",
        "sort -o --compress-program=gzip rc",
        "sort --output --co=gzip rc",
    ] {
        let asks = scan(line);
        assert!(reads_inside(&asks), "{line}: {asks:?}");
        assert!(!asks_command(&asks, "gzip"), "{line}: {asks:?}");
    }
    // An output or temporary folder named by an expansion may be anywhere,
    // so these ask for the exact command; the expansion is still read as
    // the option's value, never as a compressor.
    for line in [
        "sort -o \"$out\" rc",
        "sort -nt \"$sep\" -T \"$dir\" -S \"$size\" rc",
        "sort --key=\"$key\" --output \"$out\" rc",
        "sort --field-separator \"$sep\" --temporary-directory \"$dir\" --buffer-size \"$size\" rc",
        "sort -o \"$out\" -- --compress-program=gzip",
    ] {
        let asks = scan(line);
        assert!(unknown_cwd(&asks), "{line}: {asks:?}");
        assert!(!unreadable(&asks), "{line}: {asks:?}");
        assert!(!asks_command(&asks, "gzip"), "{line}: {asks:?}");
    }
    for line in [
        "sort -S \"$mem\" --compress-prog=gzip rc",
        "sort -o -- --co gzip rc",
        "sort -ko --compress-program gzip rc",
        "sort --check --compress-program=gzip rc",
    ] {
        let asks = scan(line);
        assert!(asks_command(&asks, "gzip"), "{line}: {asks:?}");
    }
    for line in ["sort -o $out rc", "sort -k2 -n $t.square.txt"] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line}: {asks:?}");
    }
}

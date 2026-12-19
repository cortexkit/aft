//! Where `cd` goes, read the way bash reads its words, and where the scan
//! can't tell.
//!
//! Each row that expects an ask was run with bash 5.2 from
//! `/workspace/project` (with `sub/inner`, `s1`, `rc` and `rcx` in it and
//! `/workspace/other` next to it), and bash wrote or deleted something
//! outside the project. The scan must give an unreadable ask, the
//! unknown-directory ask or a folder ask for what bash touched; before these
//! tests it gave none of them.

use super::redirect_args_tests::{scan, unreadable};
use super::{scan::UNKNOWN_CWD_PERMISSION_REASON, PermissionAsk, PermissionKind};

pub(super) fn unknown_cwd(asks: &[PermissionAsk]) -> bool {
    asks.iter()
        .any(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
}

/// Compares component by component, so Windows separators match too.
pub(super) fn reports(asks: &[PermissionAsk], tail: &str) -> bool {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .any(|target| target.path.ends_with(tail))
}

/// The line asks before bash writes or deletes outside the project.
pub(super) fn asks_for_outside(asks: &[PermissionAsk]) -> bool {
    unreadable(asks)
        || unknown_cwd(asks)
        || ["workspace/w", "workspace/victim", "workspace/other"]
            .iter()
            .any(|tail| reports(asks, tail))
}

/// The line reads as understood, inside the project.
pub(super) fn reads_inside(asks: &[PermissionAsk]) -> bool {
    !unreadable(asks)
        && !unknown_cwd(asks)
        && !asks
            .iter()
            .any(|ask| ask.kind == PermissionKind::ExternalDirectory)
}

/// Lines whose check gives a wrong answer, with what it gave, so a failure
/// names every row at once.
pub(super) fn failures<'a>(
    rows: &[(&'a str, &'a str)],
    scan: impl Fn(&str) -> Vec<PermissionAsk>,
    ok: impl Fn(&[PermissionAsk]) -> bool,
) -> Vec<String> {
    rows.iter()
        .filter_map(|(id, line)| {
            let asks = scan(line);
            (!ok(&asks)).then(|| format!("{id} {line:?}: {asks:?}"))
        })
        .collect()
}

#[test]
fn a_cd_word_with_an_expansion_leaves_the_directory_unknown() {
    // Each expansion gives no word, so bash runs a one-operand `cd` and
    // moves (or, in P14 and P15, gets the option `-P` first).
    let rows = [
        ("P1", "cd .. $EMPTY && echo x > victim"),
        ("P2", "cd .. $EMPTY; echo x > victim"),
        ("P3", "cd .. \"$@\" && x > w"),
        ("P4", "cd .. ${EMPTY:+y} && x > w"),
        ("P5", "cd .. $(true) && x > w"),
        ("P6", "cd .. `true` && x > w"),
        ("P7", "cd $EMPTY .. && x > w"),
        ("P8", "cd .. ${EMPTY} && x > w"),
        ("P14", "X=-P; cd \"$X\" .. && x > w"),
        ("P15", "set -- -P; cd \"$@\" .. && x > w"),
        ("P16", "cd -P $EMPTY .. && x > w"),
        ("P19", "command cd .. $EMPTY && x > w"),
        ("P20", "cd -- .. $EMPTY && x > w"),
        ("P21", "cd .. $EMPTY || exit; x > w"),
        ("P22", "cd .. ${EMPTY[@]} && x > w"),
        ("P23", "cd .. \"${EMPTY[@]}\" && x > w"),
        ("P24", "cd .. $* && x > w"),
        ("P30", "cd .. $EMPTY && rm -r other"),
        ("P31", "cd .. \"${@}\" && x > w"),
        ("P32", "cd .. $@ && x > w"),
        ("P33", "cd .. ${EMPTY#x} && x > w"),
        ("P34", "cd -L $EMPTY .. && x > w"),
        ("P35", "cd .. $EMPTY; x > w"),
        // A glob may match no file (`nullglob`) or several.
        ("glob", "cd .. nomatch* && x > w"),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn cd_words_are_read_after_quote_removal() {
    let rows = [
        // A quoted or escaped option is still an option.
        ("Q1", "cd \"-P\" .. && x > w"),
        ("Q2", "cd \"--\" .. && x > w"),
        ("Q3", "cd '-L' .. && x > w"),
        ("Q4", "cd \"-P\" ..; x > w"),
        ("Q5", "command cd \"--\" .. && x > w"),
        ("Q7", "cd \\-P .. && x > w"),
        ("Q10", "cd -\"\"P .. && x > w"),
        ("Q11", "cd \"\"-P .. && x > w"),
        // A quoted `-` is OLDPWD.
        ("Q6", "cd .. && cd project && cd \"-\" && x > w"),
        // Backslashes escape the next character.
        ("Q8", "cd \\.\\. && x > w"),
        ("Q9", "cd .\\. && x > w"),
        ("Q29", "cd \\.\\.; x > w"),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // `cd \/` goes to the root folder, where bash writes `/w`.
    let asks = scan("cd \\/ && x > w");
    assert!(!reads_inside(&asks), "{asks:?}");
}

#[test]
fn path_arguments_and_redirect_targets_are_read_after_quote_removal() {
    let rows = [
        ("Q20", "touch \\.\\./w"),
        ("Q21", "x > \\.\\./w"),
        ("Q22", "x > .\\./w"),
        ("Q23", "rm -r \\.\\./other"),
        ("Q24", "rm -r .\\./other"),
        ("Q25", "cp rc \\.\\./other/"),
        ("Q31", "mv rc s\\1/../\\.\\./other/"),
        // A quoted part and an escaped letter join into `../w`.
        ("dq", "x > \"..\"/\\w"),
        // After `--` every word is a path, even one spelled like an option.
        ("operands", "mkdir -- -x; rm -r -- -x/../../other"),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Both quoted redirects keep the backslashes. Windows treats them as
    // path separators, making the target rooted rather than project-relative.
    for (line, windows_target) in [
        (r#"x > "\.\."/w"#, Some("/w")),
        (r"x > '\.\.'/w", Some("/w")),
        (r"cat \~/x", None),
    ] {
        let asks = scan(line);
        let correct = match (cfg!(windows), windows_target) {
            (true, Some(target)) => {
                reports(&asks, target) && !unreadable(&asks) && !unknown_cwd(&asks)
            }
            _ => reads_inside(&asks),
        };
        assert!(correct, "{line:?}: {asks:?}");
    }
}

#[test]
fn a_glob_that_may_leave_its_prefix_asks() {
    let rows = [
        ("Q15", "cd sub/*/../.. && x > ../w"),
        ("Q16", "cd sub/*/../../.. && x > w"),
        ("Q17", "touch sub/*/../../../other/w"),
        ("Q18", "x > sub/*/../../../other/w"),
        ("Q19", "cat sub/*/../../../other/../project/rc"),
        ("Q26", "rm -r sub/*/../../../other"),
        ("Q27", "cp rc sub/*/../../../other/"),
        ("Q28", "x > sub/*/../../../other"),
        ("leading", "rm -r */../../other"),
        // Before bash 5.2, `.*` matches `..`.
        ("dots", "chmod -R 777 .*"),
        ("dots-after-dir", "rm -r ./.?"),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for line in [
        "rm -r sub/*.o",
        "touch src/*/x",
        "cat ./*.rs",
        "rm -r .git*",
    ] {
        assert!(reads_inside(&scan(line)), "{line:?}: {:?}", scan(line));
    }
}

#[test]
fn a_pattern_at_the_start_of_a_path_is_checked_in_the_working_directory() {
    // A shell root like `/etc` isn't always mappable on Windows. The
    // relative `cd` keeps the scan independent of the installed shell.
    let project = std::path::Path::new(if cfg!(windows) {
        "C:/workspace/project"
    } else {
        "/workspace/project"
    });
    let asks = super::scan::scan_with_project_root("cd ../other && rm *", project, project);
    assert!(reports(&asks, "other"), "{asks:?}");
}

#[test]
fn cd_or_exit_is_trusted_only_where_the_exit_ends_the_shell_and_the_guard_runs() {
    let rows = [
        // The exit runs in a background job.
        ("G1", "cd nope || { exit & }; x > ../w"),
        ("G15", "cd nope || { :; exit & }; x > ../w"),
        ("G54", "cd nope || { exit 1 & }; rm -r ../other"),
        // A redirect that fails skips the exit or the group.
        ("G3", "cd nope || exit < missing; x > ../w"),
        ("G4", "cd nope || exit > .; x > ../w"),
        ("G5", "cd nope || exit >&9; x > ../w"),
        ("G52", "cd nope || exit 0 <missing; x > ../w"),
        ("G14", "cd nope || { exit; } > .; x > ../w"),
        ("G27", "cd nope || { exit; } 2>&9; x > ../w"),
        ("G53", "cd nope || { echo failed; exit 1; } >&9; x > ../w"),
        ("G24", "cd nope || exit <<EOF; x > ../w\nhi\nEOF"),
        // The guarded list may not run at all.
        ("G7", "{ cd nope || exit; } < missing; x > ../w"),
        ("G26", "{ cd nope || exit; } > .; x > ../w"),
        ("G8", "if false; then cd sub || exit; fi; x > ../w"),
        ("G9", "false && { cd sub || exit; }; x > ../w"),
        ("G10", "case a in b) cd sub || exit;; esac; x > ../w"),
        ("G11", "while false; do cd sub || exit; done; x > ../w"),
        ("G12", "for i in; do cd sub || exit; done; x > ../w"),
        ("G13", "true || { cd sub || exit; }; x > ../w"),
        ("G28", "until true; do cd sub || exit; done; x > ../w"),
        ("G29", "[[ -d nope ]] && { cd nope || exit; }; x > ../w"),
        ("G50", "[ -d nope ] && { cd nope || exit; }; rm -r ../other"),
        (
            "G51",
            "if [ -d nope ]; then cd nope || exit 1; fi; rm -r ../other",
        ),
        // A sourced file can define `exit`.
        ("G25", ". ./rcx; cd nope || exit; x > ../w"),
        ("eval", "eval 'exit() { :; }'; cd nope || exit; x > ../w"),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Where the guard always runs and `exit` ends the shell, the line still
    // reads inside the project.
    let rows = [
        ("G36", "cd sub || exit; x > ../w"),
        ("G2", "cd sub || exit 1 2; x > ../w"),
        ("group", "cd sub || { echo no; exit 1; }; x > ../w"),
        ("in-group", "{ cd sub || exit; }; x > ../w"),
        ("subshell", "(cd sub || exit; x > ../w)"),
        ("newline", "cd sub || exit\nx > ../w"),
    ];
    let wrong = failures(&rows, scan, reads_inside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_loop_body_that_changes_directory_is_checked_from_any_directory() {
    let rows = [
        ("L6", "for i in 1 2; do echo x > w; cd ..; done"),
        ("L7", "for i in a b; do x > w$i; cd ..; done"),
        ("L21", "for i in 1 2; do x > w; cd sub; done"),
        ("L31", "for i in 1 2; do rm -r other; cd ..; done"),
        (
            "L32",
            "while :; do x > w; cd ..; [ -e stop ] && break; [ -e other ] && break; done",
        ),
        ("L33", "for i in 1 2; do cd ..; done; x > w"),
        (
            "condition",
            "while true > w; do cd ..; [ -d other ] || break; done",
        ),
        ("pushd", "for i in 1 2; do rm -r other; pushd .. ; done"),
        (
            "command",
            "for i in 1 2; do rm -r other; command cd ..; done",
        ),
        (
            "nested",
            "for i in 1; do for j in 1 2; do rm -r other; cd ..; done; done",
        ),
    ];
    let wrong = failures(&rows, scan, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A `cd` in a child shell inside the loop doesn't move the loop's shell.
    for line in [
        "for i in 1 2; do (cd sub && x > w); x > w; done",
        "for i in a b; do x > w; done",
    ] {
        assert!(reads_inside(&scan(line)), "{line:?}: {:?}", scan(line));
    }
}

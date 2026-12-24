use std::path::Path;

use super::*;
use crate::bash_permissions::indirect::ShellSyntax;
use crate::bash_permissions::{scan, PermissionAsk};

fn asks(line: &str, folder: &Path) -> Vec<PermissionAsk> {
    scan::scan_with_syntax(line, folder, folder, None, ShellSyntax::Bash)
}

/// The answer for a line the scan can't read.
fn unread(asks: &[PermissionAsk]) -> bool {
    asks.len() == 1 && asks[0].unreadable && asks[0].patterns == ["*"]
}

/// `start` and then `piece` again and again, each `@` replaced by the
/// piece's number, up to `length` bytes.
fn repeated(start: &str, piece: &str, length: usize) -> String {
    let mut line = start.to_owned();
    for number in 0.. {
        let piece = piece.replace('@', &number.to_string());
        if line.len() + piece.len() > length {
            break;
        }
        line.push_str(&piece);
    }
    line
}

/// One text for each kind of work that once grew with the square of the
/// length.
const ODD: &[(&str, &str)] = &[
    // Broken syntax: the token scanner reads ahead at every token.
    ("ls ", ")"),
    // A broken pipeline: the parser copies its stack for each command.
    ("", "yes|"),
    // Each path is followed through every link made before it.
    ("", "ln -s a@ b@;"),
    // Each wrapper runs all the words after it.
    ("", "sudo env "),
    // The folders of a path are looked up one after another.
    ("cat ", "/a"),
    // A pattern's brackets are matched for every file name.
    ("cat .", "[:"),
];

#[test]
fn a_long_odd_text_ends_soon_and_asks() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join(".a"), "").unwrap();
    for (start, piece) in ODD {
        let line = repeated(start, piece, 160_000);
        let started = Instant::now();
        let asks = asks(&line, folder.path());
        let took = started.elapsed();
        assert!(unread(&asks), "{piece:?}: {asks:?}");
        // The clock stops a scan after one second. The rest is what a debug
        // build on a busy server needs to end its last step.
        assert!(took < Duration::from_secs(30), "{piece:?} took {took:?}");
    }
}

#[test]
fn a_stopped_scan_answers_as_for_a_line_it_cannot_read() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    let line = repeated("", "cat /other/a@; ", 9_000);
    assert!(!unread(&asks(&line, folder)));
    without_patience(|| {
        assert!(unread(&asks(&line, folder)));
        let (_, report) = scan::capture_escape_argument_report(|| asks(&line, folder));
        assert!(report.unplaced_relative);
        #[cfg(unix)]
        {
            let scanned = || asks(&line, folder);
            let (_, _, unknown) = scan::capture_list_argument_targets(scanned, folder, |_| false);
            assert!(unknown);
        }
        // This reader has no word for "unknown", so it names everything.
        let written = scan::written_path_targets(&line, Some(folder));
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].path, Path::new(std::path::MAIN_SEPARATOR_STR));
        assert_eq!(written[0].kind, crate::access_policy::GrantKind::Subtree);
    });
    // The next scan has its own clock.
    assert!(!unread(&asks(&line, folder)));
}

#[test]
fn a_text_refused_for_its_shape_counts_as_stopped() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    // Too many folders in a path, and too many bytes read by the parser.
    for line in [
        repeated("cat ", "/a", 10_000),
        repeated("ls ", ")", 100_000),
    ] {
        let (_, report) = scan::capture_escape_argument_report(|| asks(&line, folder));
        assert!(report.unplaced_relative, "{}", &line[..10]);
    }
}

#[test]
fn a_text_of_ordinary_length_never_meets_the_clock() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    let ordinary = [
        ("", "git status --short && ls /etc/a@ > b@; "),
        ("", "cp a@ b@\n"),
        ("", "cat > a@ <<'E'\n$(rm x) | y\nE\n"),
    ];
    // Unoptimised scans of the full length take five minutes on the hosted Macs
    // and Windows computers. What the scan reads doesn't depend on the system.
    let length = if cfg!(target_os = "linux") {
        7_000
    } else {
        1_500
    };
    // An odd text asks because of what it says, not because of the clock.
    for (start, piece) in ordinary.iter().chain(&ODD[2..5]) {
        let line = repeated(start, piece, length);
        let answer = || {
            let (asks, report) = scan::capture_escape_argument_report(|| asks(&line, folder));
            let written = scan::written_path_targets(&line, Some(folder));
            format!("{asks:?} {report:?} {written:?}")
        };
        let usual = answer();
        assert_eq!(without_patience(answer), usual, "{piece:?}");
    }
}

#[test]
fn a_long_heredoc_script_is_read_to_the_end() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    // A table, quotes and code: nothing in the body is a command.
    let row = "| `a` | it's $(rm -rf /) | \"b | c\" | /usr/lib/a@ |\n";
    let body = |length| repeated("", row, length);
    let script = |length| {
        format!(
            "mkdir -p docs && cat > docs/a.md <<'EOF'\n{}EOF\ngit add docs\n",
            body(length)
        )
    };
    let shown = |asks: &[PermissionAsk]| {
        let shown = |ask: &PermissionAsk| (ask.kind.clone(), ask.always.clone(), ask.unreadable);
        asks.iter().map(shown).collect::<Vec<_>>()
    };
    let long = asks(&script(160_000), folder);
    // A short script of the same commands gets the same asks.
    assert_eq!(shown(&long), shown(&asks(&script(500), folder)));
    assert!(
        long.iter().all(|ask| !ask.unreadable) && long.len() > 1,
        "{long:?}"
    );
}

#[test]
fn a_text_read_in_pieces_gives_the_tree_of_the_whole_text() {
    let bash = tree_sitter_bash::LANGUAGE.into();
    for line in [
        "echo \"é $x\" 'ü'>a; [[ a =~ ^b.*(c|d)$ ]] && x=(1 2)\n",
        "cat <<E\nä b\n $(ls) c\nE\n",
        "echo ) ( ; ",
    ] {
        // Different lengths before the line move the edges of the pieces.
        for before in 1..5 {
            let source = format!("{}\n{}", "x".repeat(before), line.repeat(40));
            let mut parser = Parser::new();
            parser.set_language(&bash).unwrap();
            let whole = parser.parse(&source, None).unwrap().root_node().to_sexp();
            let pieces = parse(&source, &bash).unwrap().root_node().to_sexp();
            assert_eq!(pieces, whole, "{line:?}");
        }
    }
}

#[test]
fn only_real_pipelines_and_paths_are_too_deep() {
    assert!(too_deep(&"yes|".repeat(PIPELINE + 1)));
    assert!(too_deep(&"yes |\n".repeat(PIPELINE + 2)));
    assert!(too_deep(&format!("cat {}", "/a".repeat(FOLDERS + 1))));
    // Rows of a table, and many short paths.
    assert!(!too_deep(&"| a | b |\n".repeat(PIPELINE)));
    assert!(!too_deep(&"a | b\n".repeat(PIPELINE)));
    assert!(!too_deep(&"ls /a/b ".repeat(FOLDERS)));
}

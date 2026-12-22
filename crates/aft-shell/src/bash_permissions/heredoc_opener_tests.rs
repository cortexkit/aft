//! A heredoc opener line with literal redirects before a pipe, such as
//! `cat <<'EOF' 2>&1 | tail`. tree-sitter-bash cannot parse a pipe after the
//! redirects that follow a heredoc delimiter, although bash runs the line
//! like the same command with those redirects written before `<<`. These
//! lines must read like that command, and every other shape on an opener
//! line stays unreadable.

use std::collections::HashSet;
#[cfg(unix)]
use std::path::Path;

use super::{
    executable_case::ExecutableNames, indirect::ShellSyntax, scan::scan_with_syntax_and_names,
    PermissionAsk, PermissionKind,
};

fn asks_with(line: &str, syntax: ShellSyntax, bounded: bool) -> Vec<PermissionAsk> {
    let project = tempfile::tempdir().unwrap();
    let launch: HashSet<String> = ["PATH", "HOME"].into_iter().map(str::to_owned).collect();
    scan_with_syntax_and_names(
        line,
        project.path(),
        project.path(),
        None,
        syntax,
        ExecutableNames::EXACT,
        bounded.then_some(&launch),
    )
}

/// The asks as comparable text, with every occurrence of `drop` removed from
/// each pattern.
fn rendered(asks: &[PermissionAsk], drop: &str) -> Vec<String> {
    asks.iter()
        .map(|ask| {
            let patterns: Vec<String> = ask
                .patterns
                .iter()
                .map(|pattern| pattern.replacen(drop, "", 1))
                .collect();
            format!(
                "{:?} {patterns:?} always={:?} reason={:?} unreadable={}",
                ask.kind, ask.always, ask.reason, ask.unreadable
            )
        })
        .collect()
}

/// Unreadable with no known launch environment and with a known one.
fn unreadable_with(line: &str, syntax: ShellSyntax) -> bool {
    [false, true].into_iter().all(|bounded| {
        asks_with(line, syntax, bounded)
            .iter()
            .any(|ask| ask.unreadable)
    })
}

fn unreadable(line: &str) -> bool {
    unreadable_with(line, ShellSyntax::Bash)
}

/// The bash asks: each one's patterns and `always` suggestions.
fn bash_asks(asks: &[PermissionAsk]) -> Vec<(Vec<String>, Vec<String>)> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .map(|ask| (ask.patterns.clone(), ask.always.clone()))
        .collect()
}

fn pair(patterns: &[&str], always: &[&str]) -> (Vec<String>, Vec<String>) {
    (
        patterns.iter().map(|p| (*p).to_owned()).collect(),
        always.iter().map(|p| (*p).to_owned()).collect(),
    )
}

/// `line` scans like the same line with `redirect` removed, in both launch
/// modes, apart from the redirect's own text in the owner's pattern. The
/// owner's pattern keeps the line as written.
fn assert_reads_like_without(line: &str, redirect: &str, syntax: ShellSyntax) {
    let without = line.replacen(redirect, "", 1);
    for bounded in [false, true] {
        let with = asks_with(line, syntax, bounded);
        assert_eq!(
            rendered(&with, redirect),
            rendered(&asks_with(&without, syntax, bounded), ""),
            "{line:?} against {without:?}, bounded={bounded}"
        );
    }
}

#[test]
fn heredoc_opener_redirect_before_a_pipe_reads_each_command() {
    for line in [
        "cat <<'EOF' 2>&1 | tail -5\nbody\nEOF\n",
        "cat <<'EOF' 2>&1 | tail\nbody\nEOF\n",
        "python3 - <<'PY' 2>&1 | head\nprint(1)\nPY\n",
    ] {
        for bounded in [false, true] {
            let asks = asks_with(line, ShellSyntax::Bash, bounded);
            assert!(!asks.iter().any(|ask| ask.unreadable), "{line:?}: {asks:?}");
            assert!(
                asks.iter().all(|ask| ask.kind == PermissionKind::Bash),
                "{line:?}: {asks:?}"
            );
        }
    }
    let asks = asks_with(
        "cat <<'EOF' 2>&1 | tail -5\nbody\nEOF\n",
        ShellSyntax::Bash,
        false,
    );
    assert_eq!(
        bash_asks(&asks),
        [
            pair(
                &["cat <<'EOF' 2>&1 | tail -5\nbody\nEOF", "cat"],
                &["cat *"]
            ),
            pair(&["tail -5"], &["tail *"]),
        ]
    );
    let asks = asks_with(
        "python3 - <<'PY' 2>&1 | head\nprint(1)\nPY\n",
        ShellSyntax::Bash,
        false,
    );
    assert_eq!(
        bash_asks(&asks),
        [
            pair(
                &["python3 - <<'PY' 2>&1 | head\nprint(1)\nPY", "python3 -"],
                &["python3 *"]
            ),
            pair(&["head"], &["head *"]),
        ]
    );
}

#[test]
fn heredoc_opener_file_redirect_before_a_pipe_reads_each_command() {
    let line = "cat <<EOF >out.txt | cat\nbody\nEOF\n";
    for bounded in [false, true] {
        let asks = asks_with(line, ShellSyntax::Bash, bounded);
        assert_eq!(
            bash_asks(&asks),
            [
                pair(&["cat <<EOF >out.txt | cat\nbody\nEOF", "cat"], &["cat *"]),
                pair(&["cat"], &["cat *"]),
            ],
            "{asks:?}"
        );
        // `out.txt` is inside the project, so no folder ask.
        assert_eq!(asks.len(), 2, "{asks:?}");
    }
}

/// Removing the redirects gives a line the grammar already reads; the
/// repaired line must read the same, under bash and a POSIX shell.
#[test]
fn heredoc_opener_redirect_reads_like_the_line_without_it() {
    for (line, redirect) in [
        ("cat <<'EOF' 2>&1 | tail -5\nbody\nEOF\n", " 2>&1"),
        ("cat <<'EOF' >&2 | tail -5\nbody\nEOF\n", " >&2"),
        ("cat <<-'EOF' 2>&1|grep x\n\tbody\n\tEOF\n", " 2>&1"),
        ("cat <<EOF 2>&1 | tail\nplain $HOME ${USER}\nEOF\n", " 2>&1"),
        ("python3 - <<'PY' 2>&1 | head\nprint(1)\nPY\n", " 2>&1"),
        (
            "cat <<'EOF' >/dev/null 2>&1 | wc -l\nbody\nEOF\n",
            " >/dev/null 2>&1",
        ),
        // The stream rules see the same pipe into a shell.
        ("cat <<'EOF' 2>&1 | bash\ngit push\nEOF\n", " 2>&1"),
        ("cat <<'EOF' 2>&1 | sh -s\ngit push\nEOF\n", " 2>&1"),
    ] {
        for syntax in [ShellSyntax::Bash, ShellSyntax::Posix] {
            assert_reads_like_without(line, redirect, syntax);
        }
    }
    // `|&` is bash syntax; a POSIX shell keeps refusing it.
    let line = "cat <<'EOF' >/dev/null 2>&1 |& tail\nbody\nEOF\n";
    assert_reads_like_without(line, " >/dev/null 2>&1", ShellSyntax::Bash);
    assert!(unreadable_with(line, ShellSyntax::Posix), "{line:?}");
    let line = "cat <<'EOF' &>/dev/null | tail\nbody\nEOF\n";
    assert!(!unreadable(line), "{line:?}");
    assert!(unreadable_with(line, ShellSyntax::Posix), "{line:?}");
}

#[cfg(unix)]
#[test]
fn heredoc_opener_redirect_target_outside_the_project_is_listed() {
    let resolve = |path: &Path| crate::system_temp::resolve_with_existing_ancestors(path);
    for line in [
        "cat <<'EOF' 2>/etc/zz7 | tail\nbody\nEOF\n",
        "cat <<'EOF' >>/etc/zz7 2>&1 | tail\nbody\nEOF\n",
        "cat <<'EOF' &>/etc/zz7 | tail\nbody\nEOF\n",
    ] {
        let asks = asks_with(line, ShellSyntax::Bash, false);
        assert!(!asks.iter().any(|ask| ask.unreadable), "{line:?}: {asks:?}");
        let expected = resolve(Path::new("/etc/zz7"));
        assert!(
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory
                    && ask
                        .targets
                        .iter()
                        .any(|target| resolve(&target.path) == expected)),
            "{line:?}: {asks:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn heredoc_redirect_placement_matrix_preserves_shell_and_path_rules() {
    use crate::access_policy::AccessOperation;
    use std::collections::HashMap;

    let project = tempfile::tempdir().unwrap();
    // Files under /etc are outside the project and cannot be approved as a
    // group. The scanner must name each file separately without running bash.
    let cwd = Path::new("/etc").canonicalize().unwrap();
    let redirects = ["2>&1", ">out.txt", "2>/dev/null", ">>log.txt", "1>&2"];
    let redirect_sets = std::iter::once(vec![])
        .chain(redirects.map(|r| vec![r]))
        .chain(
            redirects
                .into_iter()
                .flat_map(|first| redirects.into_iter().map(move |second| vec![first, second])),
        );
    let mut checked = 0;
    for redirects in redirect_sets {
        for split in 0..=redirects.len() {
            for (head, body) in [
                ("cat", "hello"),
                ("cat -", "hello"),
                ("python3 -", "print('hello')"),
            ] {
                for opener in ["<<EOF", "<<'EOF'", "<<\"EOF\"", "<<-EOF"] {
                    let line = [head]
                        .into_iter()
                        .chain(redirects[..split].iter().copied())
                        .chain([opener])
                        .chain(redirects[split..].iter().copied())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let tab = if opener == "<<-EOF" { "\t" } else { "" };
                    for (suffix, pipe, and) in [
                        ("", false, false),
                        (" | grep -v Warn", true, false),
                        (" && echo done", false, true),
                        (" | grep -v Warn && echo done", true, true),
                    ] {
                        let command = format!("{line}{suffix}\n{tab}{body}\n{tab}EOF");
                        let asks = scan_with_syntax_and_names(
                            &command,
                            project.path(),
                            &cwd,
                            // Artifact reads are exempt here, not the working directory read.
                            Some(&|_| true),
                            ShellSyntax::Bash,
                            ExecutableNames::EXACT,
                            None,
                        );
                        assert!(
                            !asks.iter().any(|ask| ask.unreadable),
                            "{command:?}: {asks:?}"
                        );
                        let bash = bash_asks(&asks);
                        assert_eq!(
                            bash.len(),
                            1 + usize::from(pipe) + usize::from(and),
                            "{command:?}: {asks:?}"
                        );
                        assert_eq!(
                            bash.iter()
                                .any(|(patterns, _)| patterns == &["grep -v Warn"]),
                            pipe,
                            "{command:?}: {asks:?}"
                        );
                        assert_eq!(
                            bash.iter().any(|(patterns, _)| patterns == &["echo done"]),
                            and,
                            "{command:?}: {asks:?}"
                        );

                        // Descriptor duplicates are not file targets and /dev/null is exempt.
                        let actual: HashMap<_, _> = asks
                            .iter()
                            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
                            .flat_map(|ask| {
                                ask.targets
                                    .iter()
                                    .map(|target| (target.path.clone(), target.operation))
                            })
                            .collect();
                        let expected: HashMap<_, _> = [(">out.txt", "out.txt"), (">>log.txt", "log.txt")]
                                .into_iter()
                                .filter(|(redirect, _)| redirects.contains(redirect))
                                .map(|(_, file)| (cwd.join(file), AccessOperation::Write))
                                 // Python and relative output redirects can both write
                                 // in the working folder, even when cat only reads.
                                .chain([(
                                    cwd.clone(),
                                     if head.starts_with("python3")
                                         || redirects.iter().any(|r| matches!(*r, ">out.txt" | ">>log.txt"))
                                     {
                                        AccessOperation::Write
                                    } else {
                                        AccessOperation::Read
                                    },
                                )])
                                .collect();
                        assert_eq!(actual, expected, "{command:?}: {asks:?}");
                        checked += 1;
                    }
                }
            }
        }
    }
    assert_eq!(checked, 4_128);
}

#[test]
fn heredoc_opener_lines_outside_the_repair_stay_unreadable() {
    for line in [
        // Bash opens these as sockets, not files.
        "cat <<'EOF' >/dev/tcp/127.0.0.1/9 | tail\nbody\nEOF\n",
        "cat <<'EOF' 2>/dev/udp/127.0.0.1/9 | tail\nbody\nEOF\n",
        // A redirect target that runs a command.
        "cat <<'EOF' >\"$(git push)\" | tail\nbody\nEOF\n",
        "cat <<'EOF' >$(git push) | tail\nbody\nEOF\n",
        "cat <<'EOF' >`git push` | tail\nbody\nEOF\n",
        "cat <<'EOF' >$OUT | tail\nbody\nEOF\n",
        // An unquoted body whose expansion runs a command: bash expands it
        // when it performs the redirect, so its order against the moved
        // redirects matters.
        "cat <<EOF 2>&1 | tail\n$(git push)\nEOF\n",
        "cat <<EOF >out.txt | tail\n`git push`\nEOF\n",
        "cat <<EOF 2>&1 | tail\n${x:=$(git push)}\nEOF\n",
        "cat <<EOF 2>&1 | tail\n$((x[$(git push)]))\nEOF\n",
        // Redirects of stdin, or targets that name a descriptor: their
        // order against the heredoc decides what the command reads.
        "cat <<'EOF' >/dev/stdin | tail\nbody\nEOF\n",
        "cat <<'EOF' >/dev/fd/0 | tail\nbody\nEOF\n",
        "cat <<'EOF' >/proc/self/fd/0 | tail\nbody\nEOF\n",
        "cat <<'EOF' >&0 | tail\nbody\nEOF\n",
        "cat <<'EOF' 0>out.txt | tail\nbody\nEOF\n",
        "cat <<'EOF' <in.txt | tail\nbody\nEOF\n",
        "cat <<'EOF' 2>&- | tail\nbody\nEOF\n",
        "cat <<'EOF' >&out.txt | tail\nbody\nEOF\n",
        "cat 3<<'EOF' 2>&1 | tail\nbody\nEOF\n",
        // Two heredocs on one opener line.
        "cat <<A 2>&1 <<B | cat\na\nA\nb\nB\n",
        "cat <<A <<B 2>&1 | cat\na\nA\nb\nB\n",
        "cat <<A 2>&1 | cat <<B\na\nA\nb\nB\n",
        "cat <<'EOF' 2>&1 | cat <<<x\nbody\nEOF\n",
        // A heredoc-command argument before the redirect.
        "cat <<'EOF' file.txt 2>&1 | tail\nbody\nEOF\n",
        // Line continuations on the opener line.
        "cat <<'EOF' 2>&1 \\\n| tail\nbody\nEOF\n",
        "cat <<'EOF' 2>&\\\n1 | tail\nbody\nEOF\n",
        // Other operators after the redirect are outside the repair.
        "cat <<'EOF' 2>&1 ; git push\nbody\nEOF\n",
        "cat <<'EOF' 2>&1 & git push\nbody\nEOF\n",
        // The grammar does not attach this heredoc to `cat` alone: without
        // the redirect it reads `cat` as a plain command of the `&&` list.
        // The repair cannot show that the moved redirects stay with `cat`,
        // so it refuses the line.
        "git status && cat <<'EOF' 2>&1 | tail\nbody\nEOF\n",
        // A heredoc inside a substitution.
        "echo $(cat <<'EOF' 2>&1 | tail\nbody\nEOF\n)",
    ] {
        assert!(unreadable(line), "{line:?}");
    }
}

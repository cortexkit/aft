//! `~/notes` as an operand of a copy program in the escape check.
//!
//! The copy checks need every word's exact text, because a word with an
//! expansion may be an option or name a tree the scan can't place. A word
//! that starts with an unquoted `~/` followed by plain characters is neither:
//! bash replaces `~` with `HOME` and changes nothing else in it. Such a word
//! is spelled out here before any check reads it, so it gets the same checks
//! as the full path. Any doubt leaves the word as written, which keeps its
//! unreadable ask.

use crate::bash_parse::decode_literal_word;
use tree_sitter::Node;

/// Bash builtins that can give a variable a value or run code the scan may
/// not see in this shell, so `HOME` may no longer hold its starting value.
pub(super) const MAY_CHANGE_HOME: &[&str] = &[
    ".",
    "alias",
    "bind",
    "builtin",
    "command",
    "complete",
    "compopt",
    "coproc",
    "declare",
    "enable",
    "eval",
    "exec",
    "export",
    "getopts",
    "let",
    "local",
    "mapfile",
    "printf",
    "read",
    "readarray",
    "readonly",
    "set",
    "shopt",
    "source",
    "trap",
    "typeset",
    "unset",
    "wait",
];

/// Syntax that cannot assign a variable or run code in this shell beyond the
/// commands it holds. In a line with any other syntax (an assignment, a
/// function, arithmetic, a substitution, a compound command) `HOME` may
/// change, so its `~/` words stay as written.
pub(super) const PLAIN_SYNTAX: &[&str] = &[
    "program",
    "list",
    "pipeline",
    "redirected_statement",
    "file_redirect",
    "file_descriptor",
    "command",
    "command_name",
    "word",
    "number",
    "string",
    "string_content",
    "raw_string",
    "concatenation",
    "simple_expansion",
    "variable_name",
    "special_variable_name",
    "comment",
];

/// Whether a copy program's `~/` words may be spelled out. `rsync` and `scp`
/// need every word as a literal earlier, to find options that run a program,
/// so a `~/` word left here makes those lines unreadable. (`expanded_line`
/// spells out the ones of `rsync` before the scan where it can.)
pub(super) fn is_copy_program(head: &str) -> bool {
    matches!(head, "cp" | "zip")
}

/// Whether `HOME` certainly keeps its starting value through the whole line.
pub(super) fn line_keeps_home(root: Node<'_>, source: &str) -> bool {
    !source.contains("HOME") && plain(root, source)
}

fn plain(node: Node<'_>, source: &str) -> bool {
    if node.is_error()
        || node.is_missing()
        || (node.is_named() && !PLAIN_SYNTAX.contains(&node.kind()))
    {
        return false;
    }
    if node.kind() == "command" {
        let name = node
            .child_by_field_name("name")
            .and_then(|name| decode_literal_word(&source[name.byte_range()]));
        if !name.is_some_and(|name| !MAY_CHANGE_HOME.contains(&name.as_str())) {
            return false;
        }
    }
    (0..node.child_count())
        .filter_map(|index| node.child(index as u32))
        .all(|child| plain(child, source))
}

/// The full path bash makes of `raw`, quoted as one shell word, when `raw`
/// is an unquoted `~/` followed only by plain characters.
pub(super) fn spelled_out(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("~/").filter(|rest| !rest.is_empty())?;
    if !rest
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+,@%:=".contains(c))
    {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    if !home.starts_with('/') {
        return None;
    }
    let path = format!("{}/{rest}", home.trim_end_matches('/'));
    let word = super::super::indirect::quote(&path);
    // Later checks must read the spelled-out word as exactly this path.
    (decode_literal_word(&word)? == path).then_some(word)
}

#[cfg(all(test, unix))]
mod tests {
    use crate::access_policy::AccessOperation::{Read, Write};
    use crate::bash_permissions::scan::{capture_omitted_targets, scan_with_project_root};
    use crate::bash_permissions::PermissionAsk;
    use std::path::Path;

    fn home() -> String {
        std::env::var("HOME").unwrap().trim_end_matches('/').into()
    }

    fn escape_scan(command: &str) -> (Vec<PermissionAsk>, String) {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("x"), "x").unwrap();
        let (asks, targets) =
            capture_omitted_targets(|| scan_with_project_root(command, &root, &root));
        let shown = format!("{targets:?}").replace(root.to_str().unwrap(), "<root>");
        (asks, shown)
    }

    fn unreadable(asks: &[PermissionAsk]) -> bool {
        asks.iter().any(|ask| ask.unreadable)
    }

    #[test]
    fn a_plain_home_word_is_checked_like_the_full_path() {
        let home = home();
        for command in [
            "cp x ~/aft-fixture/notes/",
            "cp x ~/aft-fixture/copy",
            "cp ~/aft-fixture/key .",
            "cp -r ~/aft-fixture x",
            "cp -rL ~/aft-fixture x",
            "cp -t ~/aft-fixture x",
            "zip r.zip ~/aft-fixture/key",
            "zip -r r.zip ~/aft-fixture",
            "cd . && cp x ~/aft-fixture/copy; echo done > log",
            // The line is written out for these (see `expanded_line`).
            "rsync -a x ~/aft-fixture/",
            "rsync -a ~/aft-fixture/ x",
            "mv x ~/aft-fixture/",
        ] {
            let (asks, targets) = escape_scan(command);
            let full = command.replace("~/", &format!("{home}/"));
            let (full_asks, full_targets) = escape_scan(&full);
            assert!(!unreadable(&asks), "{command}: {asks:?}");
            let paths = |asks: &[PermissionAsk]| {
                asks.iter()
                    .flat_map(|ask| ask.targets.clone())
                    .map(|target| {
                        let write = match target.operation {
                            Read => false,
                            Write => true,
                        };
                        (target.path, target.kind, write)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(paths(&asks), paths(&full_asks), "{command}");
            assert_eq!(targets, full_targets, "{command}");
        }
        let (asks, _) = escape_scan("cp x ~/aft-fixture/copy");
        assert!(asks.iter().flat_map(|ask| &ask.targets).any(|target| {
            target.operation == Write && target.path.ends_with(Path::new("aft-fixture/copy"))
        }));
        // The ask still shows the command as typed.
        assert!(asks
            .iter()
            .any(|ask| ask.patterns == ["cp x ~/aft-fixture/copy"]));
    }

    #[test]
    fn a_home_word_that_may_mean_something_else_stays_unreadable() {
        for command in [
            // Another spelling of the word.
            "scp -r ~/aft-fixture x",
            "cp x ~root/copy",
            "cp x ~+/copy",
            "cp x ~/$NAME",
            "cp --target-directory=~/copy x",
            // The line may give HOME another value.
            "HOME=/other; cp x ~/copy",
            "HOME=/other cp x ~/copy",
            "export HOME=/other; cp x ~/copy",
            "env HOME=/other cp x ~/copy",
            "unset HOME; cp x ~/copy",
            "read -r H\"\"OME < f; cp x ~/copy",
            "printf -v H''OME /other; cp x ~/copy",
            "export H''OME=/other; cp x ~/copy",
            "source ./setup; cp x ~/copy",
            "eval \"$CODE\"; cp x ~/copy",
            "f() { cp x ~/copy; }; f",
            "sh -c 'cp x ~/copy'",
        ] {
            let (asks, targets) = escape_scan(command);
            assert!(unreadable(&asks), "{command}: {asks:?} {targets}");
        }
    }
}

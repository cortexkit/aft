use std::borrow::Cow;

use tree_sitter::Node;

use super::{empty_rm_written, heredoc, heredoc_args, redirect_args, scan};

// Stay on the first line so shell diagnostics retain the user's line numbers.
// Check the final argv in one pass so even a large glob is cheap. Do not shift
// options out of argv: the real rm is responsible for interpreting them.
const GUARD: &str = concat!(
    "rm() { local __aft_rm_word __aft_rm_rest __aft_rm_part __aft_rm_path ",
    "__aft_rm_home= __aft_rm_first=yes __aft_rm_options=yes __aft_rm_reason ",
    "__aft_rm_display __aft_rm_message; ",
    "for __aft_rm_word in \"${HOME-}\" \"$@\"; do ",
    "case $__aft_rm_first:$__aft_rm_options:$__aft_rm_word in ",
    "yes:yes:/*) __aft_rm_rest=$__aft_rm_word;; ",
    "yes:*) __aft_rm_first=no; continue;; ",
    "no:yes:--) __aft_rm_options=no; continue;; ",
    "no:yes:-?*) continue;; ",
    "no:*:/*) __aft_rm_rest=$__aft_rm_word;; ",
    "*) case ${PWD-} in /*) __aft_rm_rest=$PWD/$__aft_rm_word;; *) continue;; esac;; esac; ",
    // Reduce slash, dot, and dot-dot components using shell string operations
    // only. In particular, do not access the filesystem to resolve symlinks.
    "__aft_rm_path=; while :; do __aft_rm_part=${__aft_rm_rest%%/*}; ",
    "case $__aft_rm_part in ''|.) ;; ..) __aft_rm_path=${__aft_rm_path%/*};; ",
    "*) __aft_rm_path=$__aft_rm_path/$__aft_rm_part;; esac; ",
    "case $__aft_rm_rest in */*) __aft_rm_rest=${__aft_rm_rest#*/};; *) break;; esac; done; ",
    "__aft_rm_path=${__aft_rm_path:-/}; ",
    "case $__aft_rm_first in yes) __aft_rm_home=$__aft_rm_path; __aft_rm_first=no; continue;; esac; ",
    "__aft_rm_reason=; case $__aft_rm_word in ",
    "/*) case ${__aft_rm_path#/} in */*) ;; ",
    "*) __aft_rm_reason='a top folder of this computer';; esac;; esac; ",
    "case $__aft_rm_reason in '') ",
    "case $__aft_rm_home in \"$__aft_rm_path\"|\"${__aft_rm_path%/}\"/*) ",
    "__aft_rm_reason='the home folder or lies above it';; esac;; esac; ",
    "case $__aft_rm_reason in '') continue;; esac; ",
    // Keep diagnostics on one line even when a path has control characters.
    "__aft_rm_display=; __aft_rm_rest=$__aft_rm_word; ",
    "while :; do case $__aft_rm_rest in *[[:cntrl:]]*) ",
    "__aft_rm_part=${__aft_rm_rest%%[[:cntrl:]]*}; ",
    "__aft_rm_display=$__aft_rm_display$__aft_rm_part'?'; ",
    "__aft_rm_rest=${__aft_rm_rest#\"$__aft_rm_part\"?};; *) break;; esac; done; ",
    "__aft_rm_message=\"rm: \\\"$__aft_rm_display$__aft_rm_rest\\\" is $__aft_rm_reason, ",
    "so nothing was deleted. (AFT checks this when a path begins with a variable, ",
    "because an empty one makes it start at /.)\"; ",
    "case ${ZSH_VERSION-} in '') command printf '%s\\n' \"$__aft_rm_message\";; ",
    "*) builtin printf '%s\\n' \"$__aft_rm_message\";; esac >&2; return 1; done; ",
    "command rm \"$@\"; }; ",
);

pub(super) fn guard<'a>(
    source: &'a str,
    command: Cow<'a, str>,
    home: Option<&str>,
) -> Cow<'a, str> {
    if !source.contains("rm") || !(source.contains(['/', '~']) || source.contains("HOME")) {
        return command;
    }
    // Quotes inside backticks can make a permission scan uncertain. The
    // runtime guard can still inspect the operands the shell actually passes.
    let Some(tree) = scan::parse_tree_best_effort(source) else {
        return command;
    };

    let mut expanded = false;
    let mut written = empty_rm_written::Checks::new(source, home);
    for node in heredoc::preorder(tree.root_node()) {
        if !matches!(node.kind(), "command" | "function_definition") {
            continue;
        }
        let Some(name) = node.child_by_field_name("name") else {
            continue;
        };
        if scan::unquote(&source[name.byte_range()]) != "rm" {
            continue;
        }
        if node.kind() == "function_definition" {
            return command;
        }
        if source[name.byte_range()].starts_with('\\') {
            continue;
        }
        let Some(mut args) = redirect_args::arguments(node, source) else {
            continue;
        };
        args.extend(heredoc_args::after_opener(node));
        written.add(
            name,
            args.into_iter().map(|arg| {
                let expansion = starts_with_expanded_dir(source, arg);
                expanded |= expansion;
                (arg, expansion)
            }),
        );
    }
    written.apply(command, if expanded { GUARD } else { "" })
}

fn starts_with_expanded_dir(source: &str, arg: Node<'_>) -> bool {
    let mut expanded = false;
    let mut pieces = vec![arg];
    while let Some(piece) = pieces.pop() {
        let text = &source[piece.byte_range()];
        match piece.kind() {
            "concatenation" | "string" => {
                pieces.extend(
                    (0..piece.child_count())
                        .rev()
                        .filter_map(|i| piece.child(i as u32)),
                );
            }
            "\"" => {}
            "simple_expansion" | "expansion" | "command_substitution" if !expanded => {
                expanded = true;
            }
            "raw_string" if text == "''" => {}
            "raw_string" => return expanded && text.starts_with("'/"),
            "word" => return expanded && (text.starts_with('/') || text.starts_with("\\/")),
            "string_content" => return expanded && text.starts_with('/'),
            _ => return false,
        }
    }
    false
}

#[cfg(all(test, unix))]
#[path = "empty_rm_tests.rs"]
mod tests;

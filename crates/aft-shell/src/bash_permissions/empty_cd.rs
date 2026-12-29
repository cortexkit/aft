use std::borrow::Cow;

use tree_sitter::Node;

use super::{heredoc, heredoc_args, redirect_args, scan};

// Stay on the first line so shell diagnostics still name the user's line numbers.
// Inspect options without shifting them away: CDPATH, `cd -`, and the builtin's
// option errors should work as usual whenever the shell still has an operand.
const GUARD: &str = concat!(
    "cd() { local __aft_cd_word __aft_cd_options __aft_cd_count=0; ",
    "if [ -n \"${ZSH_VERSION-}\" ]; then __aft_cd_options=LPqs; ",
    "elif [ -n \"${BASH_VERSION-}\" ]; then __aft_cd_options=LPe@; ",
    "else __aft_cd_options=LP; fi; ",
    "for __aft_cd_word do case \"$__aft_cd_word\" in ",
    "--) __aft_cd_count=$((__aft_cd_count + 1)); break;; ",
    "-?*) case \"${__aft_cd_word#-}\" in *[!$__aft_cd_options]*) break;; esac;; ",
    "*) break;; esac; __aft_cd_count=$((__aft_cd_count + 1)); done; ",
    "if [ \"$__aft_cd_count\" -eq \"$#\" ]; then ",
    "printf '%s\\n' \"cd: the folder's name is empty, so this command stays in $(pwd). ",
    "(AFT keeps a cd without a name from going to the home folder.)\" >&2; return 1; fi; ",
    "if [ -n \"${ZSH_VERSION-}\" ]; then builtin cd \"$@\"; else command cd \"$@\"; fi; }; ",
);

pub(crate) fn guard(source: &str) -> Cow<'_, str> {
    // Most commands have no cd; the cheap check is only a parser gate, not a
    // decision about what the shell will run.
    if !source.contains("cd") || !source.contains(['$', '`']) {
        return Cow::Borrowed(source);
    }
    let Some(tree) = scan::parse_tree(source) else {
        return Cow::Borrowed(source);
    };

    let mut has_expansion = false;
    for node in heredoc::preorder(tree.root_node()) {
        if !matches!(node.kind(), "command" | "function_definition") {
            continue;
        }
        let Some(name) = node.child_by_field_name("name") else {
            continue;
        };
        if scan::unquote(&source[name.byte_range()]) != "cd" {
            continue;
        }
        if node.kind() == "function_definition" {
            return Cow::Borrowed(source);
        }

        let Some(mut args) = redirect_args::arguments(node, source) else {
            return Cow::Borrowed(source);
        };
        args.extend(heredoc_args::after_opener(node));
        if options_only(source, &args) {
            // The function can't distinguish an intentional trip home from a
            // vanished expansion. In mixed commands, preserve both as written.
            return Cow::Borrowed(source);
        }
        has_expansion |= args.into_iter().any(can_disappear);
    }

    if has_expansion {
        Cow::Owned(format!("{GUARD}{source}"))
    } else {
        Cow::Borrowed(source)
    }
}

fn options_only(source: &str, args: &[Node<'_>]) -> bool {
    args.iter().enumerate().all(|(index, arg)| {
        let word = scan::unquote(&source[arg.byte_range()]);
        if word == "--" {
            return index + 1 == args.len();
        }
        word.strip_prefix('-').is_some_and(|options| {
            !options.is_empty() && options.bytes().all(|option| b"LPe@qs".contains(&option))
        })
    })
}

fn can_disappear(node: Node<'_>) -> bool {
    match node.kind() {
        "simple_expansion" | "expansion" | "command_substitution" => true,
        "concatenation" => {
            let mut cursor = node.walk();
            node.child_count() != 0 && node.children(&mut cursor).all(can_disappear)
        }
        _ => false,
    }
}

#[cfg(all(test, unix))]
#[path = "empty_cd_tests.rs"]
mod tests;

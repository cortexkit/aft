//! Which commands may run under the operator's login anywhere.

use super::*;

/// True when `args` may run under the operator's login even though what it
/// names has no bot binding: a known read, a command that acts only on the
/// local machine (`UNBOUND_SAFE_COMMANDS`), or a `gh api` read. Everything
/// else, including a verb or subcommand this build does not recognise and any
/// `gh auth` use that reveals or changes the operator's credentials, is not
/// safe.
pub(super) fn is_unbound_safe(args: &[OsString]) -> bool {
    if help_requested(args) {
        // Upstream `gh` prints help and runs nothing.
        return true;
    }
    let Some((verb, subcommand, head_index)) = command_head(args) else {
        // No verb: upstream `gh` prints help or its version. An argument the
        // shim cannot read might hide a verb, so it is not safe.
        return args.iter().all(|arg| arg.to_str().is_some());
    };
    // A flag before the verb is one the shim does not model: its value could
    // be what `command_head` took for the verb, so the real verb is unknown.
    if args[..head_index]
        .iter()
        .any(|arg| arg.to_str().is_none_or(|value| value.starts_with('-')))
    {
        return false;
    }
    if operator_credential_use(args).is_some() {
        return false;
    }
    if verb == "api" {
        return !api_invocation_writes(&args[head_index..]);
    }
    if verb == "browse" {
        // One location argument at most (read as the subcommand); a second
        // positional is something the shim does not model.
        let prints = ["--no-browser", "-n"];
        return prints.iter().any(|flag| has_exact_flag(args, flag))
            && nested_action(args).is_none();
    }
    let tuple = verb_tuple(verb, subcommand);
    if NESTED_ACTION_GROUPS.contains(&tuple.as_str()) {
        return matches!(nested_action(args).as_deref(), Some("list" | "view"));
    }
    if tuple == "repo set-default" {
        let views = ["--view", "-v"];
        return views.iter().any(|flag| has_exact_flag(args, flag));
    }
    READ_ONLY_ACTION_TUPLES.contains(&tuple.as_str())
        || UNBOUND_SAFE_COMMANDS.contains(&tuple.as_str())
        || local_text::UNBOUND_TUPLES.contains(&tuple.as_str())
}

/// Whether `gh` only prints help. Where another flag may take the word for its
/// value, it can be the text of a comment: `gh issue comment 7 -b --help`.
///
/// `-h` counts at the end. Where a command uses that letter for a flag with a
/// value, the value is missing there, and `gh` stops with an error. Aliases and
/// extensions get either word handed over and do with it what they want.
pub(super) fn help_requested(args: &[OsString]) -> bool {
    let Some((verb, _, _)) = command_head(args) else {
        return has_exact_flag(args, "--help");
    };
    if args[0] == "--help" {
        return true;
    }
    if !native_commands::built_in(&verb) {
        return false;
    }
    let read = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    (0..read).any(|index| {
        let word = &args[index];
        let help = word == "--help" || (word == "-h" && index + 1 == args.len() && verb != "auth");
        let may_be_a_value = index.checked_sub(1).is_some_and(|before| {
            let before = args[before].as_encoded_bytes();
            before.starts_with(b"-") && !before.contains(&b'=') && before != b"--help"
        });
        help && !may_be_a_value
    })
}

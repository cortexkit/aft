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
///
/// `gh` takes the last value of a switch, so `--help --help=false` runs the
/// command. No one needs that form for real help, so its words count wherever
/// they stand. `-h=false` still prints help: `gh` has no short form of the switch,
/// and its parser answers every `-h` that no command declares with the help.
pub(super) fn help_requested(args: &[OsString]) -> bool {
    let sets_help = |arg: &OsString| arg.as_encoded_bytes().starts_with(b"--help=");
    if args.iter().any(sets_help) {
        return false;
    }
    let Some((verb, _, _)) = command_head(args) else {
        return has_exact_flag(args, "--help");
    };
    let runs_an_extension = verb == "extension" && args.iter().any(|arg| arg == "exec");
    if !native_commands::built_in(&verb) || runs_an_extension {
        return false;
    }
    if args[0] == "--help" {
        return true;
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

/// Whether this is a request for help in a shell of the person. `gh` prints help
/// for a write as well, so no rule for writes applies to it.
pub(super) fn is_the_persons_help(args: &[OsString], relay: &RelayContext) -> bool {
    help_requested(args) && !native_guard::of_a_worker(relay)
}

/// Whether this is a harmless command that the list of commands doesn't name, in
/// a shell of the person. In a bot's checkout the rules for the bot would refuse
/// it as an unknown command. They keep doing that for a change of the settings of
/// `gh`, which is harmless for GitHub but no read.
pub(super) fn is_an_unlisted_read(
    args: &[OsString],
    manifest: &Manifest,
    relay: &RelayContext,
) -> bool {
    is_unbound_safe(args)
        && !native_commands::changes_config(args)
        && !matches!(
            classify(args, manifest, current_platform()),
            Classification::Mechanical
        )
        && !native_guard::of_a_worker(relay)
}

/// Whether a shell that must not write, or whose saved list can't be read, has to
/// treat this command as a write.
pub(crate) fn speech_protected_without_view(args: &[OsString]) -> bool {
    !is_unbound_safe(args)
}

/// True when `gh auth status` is asked to print the token: `--show-token`
/// (unless set to false), or `-t` alone or in a cluster of short flags (`-at`).
pub(super) fn shows_token(args: &[OsString]) -> bool {
    args.iter().filter_map(|arg| arg.to_str()).any(|value| {
        if value == "--show-token" {
            return true;
        }
        if let Some(setting) = value.strip_prefix("--show-token=") {
            return !setting.eq_ignore_ascii_case("false");
        }
        value
            .strip_prefix('-')
            .filter(|cluster| !cluster.starts_with('-'))
            .is_some_and(|cluster| {
                cluster.chars().all(|flag| flag.is_ascii_alphabetic()) && cluster.contains('t')
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_help_that_stays_switched_on_is_help() {
        for args in [
            &["--help"][..],
            &["--help", "issue", "comment"],
            &["issue", "comment", "--help"],
            &["issue", "comment", "7", "-b", "x", "-h"],
            &["extension", "install", "--help"],
        ] {
            assert!(help_requested(&os(args)), "{args:?}");
        }
        for args in [
            &["--help", "--help=false"][..],
            &["--help=false", "--help"],
            &["--help", "--help=0", "issue", "comment", "7", "-b", "x"],
            &["--help", "issue", "comment", "7", "-b", "x", "--help=f"],
            &["issue", "--help=false", "comment", "7", "-b", "x", "--help"],
            &["issue", "comment", "7", "--help", "--", "--help=false"],
            &["issue", "comment", "7", "--help", "-b", "--help=true"],
            &["issue", "comment", "7", "--help=false", "-h"],
            &["auth", "token", "--help", "--help="],
            // What `gh` hands to an extension isn't its own help.
            &["extension", "exec", "some-extension", "--help"],
            &["--help", "some-extension", "x"],
        ] {
            assert!(!help_requested(&os(args)), "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn help_is_switched_off_by_words_that_are_no_text_too() {
        use std::os::unix::ffi::OsStringExt as _;
        let mut args = os(&["issue", "comment", "7", "-b", "x", "--help"]);
        assert!(help_requested(&args));
        args.push(OsString::from_vec(b"--help=\xff".to_vec()));
        assert!(!help_requested(&args));
        assert!(!is_unbound_safe(&args));
    }
}

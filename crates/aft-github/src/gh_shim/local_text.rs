use std::ffi::{OsStr, OsString};

use crate::gh_shim_speech::start_view::{PROVISIONED_ENV, WORKER_POLICY_ENV};

// These commands print text locally. A help topic names what to describe,
// not a command to execute. The unbound policy also recognizes these tuples.
pub(super) const UNBOUND_TUPLES: &[&str] = &[
    "completion",
    "completion bash",
    "completion zsh",
    "completion fish",
    "completion powershell",
    "version",
    "help",
    "help alias",
    "help api",
    "help attestation",
    "help auth",
    "help browse",
    "help cache",
    "help codespace",
    "help completion",
    "help config",
    "help environment",
    "help exit-codes",
    "help extension",
    "help formatting",
    "help gist",
    "help gpg-key",
    "help issue",
    "help label",
    "help mintty",
    "help org",
    "help pr",
    "help project",
    "help reference",
    "help release",
    "help repo",
    "help ruleset",
    "help run",
    "help search",
    "help secret",
    "help ssh-key",
    "help status",
    "help variable",
    "help workflow",
];

/// Local text needs neither write authorization nor a GitHub read identity.
/// The native gh permission check still applies to the shell.
pub(super) fn for_captured_head(args: &[OsString]) -> bool {
    is_exact(args)
        && crate::environment::non_empty_var(PROVISIONED_ENV).as_deref() == Some("1")
        && crate::environment::non_empty_var(WORKER_POLICY_ENV).as_deref() != Some("1")
}

pub(super) fn is_exact(args: &[OsString]) -> bool {
    // Match the whole argv, not command_head's first two positionals. Flags
    // and trailing arguments must not inherit the local-text exception.
    match args {
        [verb] => matches!(
            verb.to_str(),
            Some("version" | "--version" | "help" | "completion")
        ),
        [verb, topic] => UNBOUND_TUPLES.iter().any(|entry| {
            entry
                .split_once(' ')
                .is_some_and(|(name, arg)| verb == OsStr::new(name) && topic == OsStr::new(arg))
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_text_exception_requires_exact_argv() {
        for raw in [
            &["config", "list"][..],
            &["alias", "list"][..],
            &["auth", "status"][..],
            &["help", "unknown"][..],
            &["help issue"][..],
            &["help", "issue", "list"][..],
            &["completion", "unknown"][..],
            &["completion", "zsh", "--help"][..],
            &["version", "--help"][..],
            &["--version", "issue", "close", "1"][..],
        ] {
            let args = raw.iter().map(OsString::from).collect::<Vec<_>>();
            assert!(!is_exact(&args), "{raw:?}");
        }
    }
}

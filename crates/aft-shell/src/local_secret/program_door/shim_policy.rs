use aft_base::config::SandboxProgramPolicy::{self, Ask, Inside};
use aft_db::asked_programs::{self, CallRule, Only, ProgramEntry, Subcommand};
use std::collections::BTreeMap;

/// If an alternate invocation has a subcommand matching the primary name,
/// that subcommand inherits the primary policy unless the alternate is set.
pub(super) fn suppressed_word(
    entry: ProgramEntry,
    policies: &BTreeMap<String, SandboxProgramPolicy>,
) -> Option<&'static str> {
    let primary = entry.program.primary.name;
    let CallRule::Only(Only::Subcommands(words)) = entry.invocation.calls else {
        return None;
    };
    (entry.invocation.name != primary
        && !policies.contains_key(entry.invocation.name)
        && policies.get(primary) == Some(&Inside)
        && words
            .iter()
            .any(|word| matches!(word, Subcommand::Exact(name) if *name == primary)))
    .then_some(primary)
}

pub(super) fn remaining_words<'a>(
    words: &'a [Subcommand],
    suppressed: Option<&'a str>,
) -> impl Iterator<Item = Subcommand> + 'a {
    words
        .iter()
        .copied()
        .filter(move |word| !matches!(word, Subcommand::Exact(name) if Some(*name) == suppressed))
}

pub(super) fn asks(rule: ProgramEntry, args: &[impl AsRef<str>], suppressed: &str) -> bool {
    // Keep the table's option parser in charge: a global option's operand
    // stays an operand, and unknown options still use its anywhere check.
    let words: Vec<_> = args
        .iter()
        .map(|arg| {
            let word = arg.as_ref();
            if word == suppressed {
                "."
            } else {
                word
            }
        })
        .collect();
    rule.asks_for_call(&words)
}

/// The daemon can use this with the current settings, including when a shim
/// was made before a setting was changed.
pub fn should_ask(
    program: &str,
    args: &[impl AsRef<str>],
    policies: &BTreeMap<String, SandboxProgramPolicy>,
) -> bool {
    let policy = policies.get(program);
    if policy == Some(&Inside) && !matches!(program, "sudo" | "su" | "doas" | "pkexec") {
        return false;
    }
    match asked_programs::lookup(program) {
        Some(entry) => suppressed_word(entry, policies)
            .map_or_else(|| entry.asks_for_call(args), |word| asks(entry, args, word)),
        None => policy == Some(&Ask) && !asked_programs::harmless_call(args, false),
    }
}

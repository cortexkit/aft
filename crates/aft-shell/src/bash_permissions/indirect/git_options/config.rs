use super::super::{option_value, word, Known, Words};

pub(in super::super) fn inert_key(lowercase: &str) -> bool {
    lowercase.starts_with("color.")
        || lowercase.starts_with("advice.")
        || matches!(
            lowercase,
            "user.name"
                | "user.email"
                | "core.quotepath"
                | "init.defaultbranch"
                | "safe.directory"
                | "log.date"
                | "log.decorate"
                | "log.abbrevcommit"
                | "diff.wserrorhighlight"
        )
}

pub(super) fn check_key(key: &str) -> Known<()> {
    // A persisted alias is not visible to the scanner when it is later used.
    inert_key(&key.to_ascii_lowercase()).then_some(()).ok_or(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Read,
    Write,
    Switch,
    Value,
}

use Action::{Read, Switch, Value, Write};

const OPTIONS: &[(&str, Action)] = &[
    ("get", Read),
    ("get-all", Read),
    ("get-regexp", Read),
    ("get-urlmatch", Read),
    ("get-color", Read),
    ("get-colorbool", Read),
    ("list", Read),
    ("add", Write),
    ("replace-all", Write),
    ("unset", Write),
    ("unset-all", Write),
    ("system", Switch),
    ("global", Switch),
    ("local", Switch),
    ("worktree", Switch),
    ("includes", Switch),
    ("no-includes", Switch),
    ("show-origin", Switch),
    ("show-scope", Switch),
    ("null", Switch),
    ("name-only", Switch),
    ("bool", Switch),
    ("int", Switch),
    ("bool-or-int", Switch),
    ("bool-or-str", Switch),
    ("path", Switch),
    ("expiry-date", Switch),
    ("fixed-value", Switch),
    ("all", Switch),
    ("append", Switch),
    ("regexp", Switch),
    ("show-names", Switch),
    ("help", Switch),
    ("type", Value),
    ("file", Value),
    ("blob", Value),
    ("default", Value),
    ("value", Value),
    ("comment", Value),
    ("url", Value),
];

pub(super) fn check(mut args: Words<'_>) -> Known<()> {
    let mut action = None;
    let parse_flags = leading_options(&mut args, &mut action)?;
    let mut explicit_subcommand = false;
    let mut more_flags = false;
    if parse_flags && action.is_none() {
        match args.first().and_then(|arg| arg.as_deref()) {
            Some("get" | "list" | "set" | "unset") => {
                action = Some(if matches!(word(args, 0)?, "get" | "list") {
                    Read
                } else {
                    Write
                });
                args = &args[1..];
                explicit_subcommand = true;
                more_flags = leading_options(&mut args, &mut action)?;
            }
            _ => {}
        }
    }
    let key = args.first();
    if explicit_subcommand {
        // Modern subcommands may parse interspersed flags. Validate their
        // spellings without letting them change the selected action.
        let mut tail = args.get(1..).unwrap_or_default();
        while more_flags && !tail.is_empty() {
            more_flags = leading_options(&mut tail, &mut action)?;
            if !tail.is_empty() {
                tail = &tail[1..];
            }
        }
    }
    // Git's legacy syntax stops parsing options at the first key. A word
    // such as `--get` after the key cannot turn a write into a read.
    match action {
        Some(Write) => check_key(key.and_then(|key| key.as_deref()).ok_or(())?),
        None if args.len() > 1 => check_key(key.and_then(|key| key.as_deref()).ok_or(())?),
        // A non-scalar expansion could supply a key and a value, not just a key.
        None if key.is_some_and(|arg| !arg.is_scalar()) => Err(()),
        _ => Ok(()),
    }
}

fn leading_options(args: &mut Words<'_>, action: &mut Option<Action>) -> Known<bool> {
    while let Some((head, rest)) = args.split_first() {
        let prefix = head.as_deref().or_else(|| head.scalar_prefix()).ok_or(())?;
        if !prefix.starts_with('-') || prefix == "-" {
            // A whole unknown word here could be a Git option or subcommand.
            return (!prefix.is_empty() || head.as_deref().is_some())
                .then_some(true)
                .ok_or(());
        }
        let flag = head.as_deref().ok_or(())?;
        *args = rest;
        if flag == "--" {
            return Ok(false);
        }
        if let Some(long) = flag.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            let flag = long_option(name)?;
            apply(flag, value, args, action)?;
        } else {
            let short = &flag[1..];
            for (index, flag) in short.char_indices() {
                match flag {
                    'l' => apply(Read, None, args, action)?,
                    'z' | 'h' => {}
                    'f' => {
                        let tail = &short[index + 1..];
                        apply(Value, (!tail.is_empty()).then_some(tail), args, action)?;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
    }
    Ok(true)
}

fn long_option(name: &str) -> Known<Action> {
    OPTIONS
        .iter()
        .find_map(|(flag, action)| (*flag == name).then_some(*action))
        .ok_or(())
}

fn apply<'a>(
    action: Action,
    value: Option<&'a str>,
    args: &mut Words<'a>,
    found: &mut Option<Action>,
) -> Known<()> {
    match (action, value) {
        (Value, value) => {
            option_value(args, value, true)?;
        }
        (Switch, None) => {}
        (Read | Write, None) if found.is_none() => *found = Some(action),
        _ => return Err(()),
    }
    Ok(())
}

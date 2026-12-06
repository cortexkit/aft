use super::{git_config_value, scalar, word, Known, Words};

mod config;

pub(super) use config::inert_key;

/// Refuse the documented forms that hand a program or script to another process.
pub(super) fn check(subcommand: &str, args: Words<'_>, known_alias: bool) -> Known<()> {
    match subcommand {
        "config" => return config::check(args),
        "bisect" => {
            if !args.is_empty() && word(args, 0)? == "run" {
                return Err(());
            }
            return Ok(());
        }
        "submodule" => {
            let mut args = args;
            while !args.is_empty() {
                match word(args, 0)? {
                    "-q" | "--quiet" => args = &args[1..],
                    "foreach" => return Err(()),
                    flag if flag.starts_with('-') && !matches!(flag, "-h" | "--help") => {
                        return Err(())
                    }
                    _ => break,
                }
            }
            return Ok(());
        }
        _ => {}
    }
    if let Some((_, options)) = TABLE.iter().find(|(names, _)| names.contains(&subcommand)) {
        options.check(args, false)
    } else if known_alias || BUILTINS_WITHOUT_CODE_OPTIONS.contains(&subcommand) {
        Ok(())
    } else {
        // Git can correct a misspelling or expand an alias from disk. Without
        // knowing the target, do not assume any subcommand's operand boundaries.
        Options::EMPTY.check(args, true)
    }
}

// These known builtins don't use the options in this table to run a program.
// For example, `add -u` updates tracked files, while `clone -u` picks a program.
const BUILTINS_WITHOUT_CODE_OPTIONS: &[&str] = &[
    "add",
    "branch",
    "cat-file",
    "checkout",
    "commit",
    "diff",
    "init",
    "log",
    "ls-files",
    "ls-tree",
    "merge",
    "merge-base",
    "mv",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "rm",
    "show",
    "stash",
    "status",
    "switch",
    "tag",
    "worktree",
];

const TABLE: &[(&[&str], Options)] = &[
    (
        &["rebase"],
        Options {
            code_short: "x",
            code_long: &["exec"],
            value_short: "CX",
            value_long: &["onto", "strategy", "strategy-option"],
            ..Options::EMPTY
        },
    ),
    (
        &["difftool"],
        Options {
            code_short: "xt",
            code_long: &["extcmd", "tool"],
            ..Options::EMPTY
        },
    ),
    (
        &["mergetool"],
        Options {
            code_short: "t",
            code_long: &["tool"],
            exact_short: true,
            ..Options::EMPTY
        },
    ),
    (
        &["grep"],
        Options {
            code_short: "O",
            code_long: &["open-files-in-pager"],
            value_short: "ABCefm",
            value_long: &[
                "after-context",
                "before-context",
                "context",
                "max-count",
                "threads",
            ],
            ..Options::EMPTY
        },
    ),
    (
        &["filter-branch"],
        Options {
            code_long: &[
                "setup",
                "env-filter",
                "tree-filter",
                "index-filter",
                "parent-filter",
                "msg-filter",
                "commit-filter",
                "tag-name-filter",
            ],
            ..Options::EMPTY
        },
    ),
    (
        &["clone"],
        Options {
            code_short: "u",
            code_long: &["upload-pack"],
            value_short: "obj",
            config: true,
            ..Options::EMPTY
        },
    ),
    (
        &["fetch", "pull", "ls-remote"],
        Options {
            code_long: &["upload-pack"],
            ..Options::EMPTY
        },
    ),
    (
        &["fetch-pack"],
        Options {
            code_long: &["upload-pack", "exec"],
            ..Options::EMPTY
        },
    ),
    (
        &["push"],
        Options {
            code_long: &["receive-pack", "exec"],
            value_short: "o",
            value_long: &["push-option"],
            ..Options::EMPTY
        },
    ),
    (
        &["send-pack"],
        Options {
            code_long: &["receive-pack", "exec"],
            ..Options::EMPTY
        },
    ),
    (
        &["archive"],
        Options {
            code_long: &["exec"],
            ..Options::EMPTY
        },
    ),
    (
        &["send-email"],
        Options {
            code_long: &["to-cmd", "cc-cmd", "header-cmd", "sendmail-cmd"],
            smtp: true,
            ..Options::EMPTY
        },
    ),
    (
        &["instaweb"],
        Options {
            code_long: &["httpd", "browser"],
            ..Options::EMPTY
        },
    ),
    (
        &["web--browse"],
        Options {
            code_long: &["browser"],
            ..Options::EMPTY
        },
    ),
];

struct Options {
    code_short: &'static str,
    code_long: &'static [&'static str],
    value_short: &'static str,
    value_long: &'static [&'static str],
    exact_short: bool,
    config: bool,
    smtp: bool,
}

impl Options {
    const EMPTY: Self = Self {
        code_short: "",
        code_long: &[],
        value_short: "",
        value_long: &[],
        exact_short: false,
        config: false,
        smtp: false,
    };

    fn check(&self, mut args: Words<'_>, fallback: bool) -> Known<()> {
        while let Some((arg, rest)) = args.split_first() {
            args = rest;
            let literal = arg.as_deref();
            let value = literal.or_else(|| arg.scalar_prefix()).ok_or(())?;
            // A scalar can still supply all or part of an option name.
            if literal.is_none() && matches!(value, "" | "-") {
                return Err(());
            }
            if value == "--" && literal.is_some() {
                break;
            }
            let consumes_next = if let Some(long) = value.strip_prefix("--") {
                let (name, attached) = long
                    .split_once('=')
                    .map_or((long, None), |(name, value)| (name, Some(value)));
                if self.code_long.iter().any(|flag| flag.starts_with(name))
                    || (fallback
                        && TABLE.iter().any(|(_, row)| {
                            row.code_long.iter().any(|flag| flag.starts_with(name))
                        }))
                {
                    return Err(());
                }
                if (self.config || fallback) && "config".starts_with(name) {
                    if literal.is_none() && attached.is_none() {
                        return Err(());
                    }
                    check_clone_config(
                        &mut args,
                        attached.map(|value| (value, literal.is_some())),
                    )?;
                } else if (self.smtp || fallback) && "smtp-server".starts_with(name) {
                    literal.ok_or(())?;
                    let server = super::option_value(&mut args, attached, false)?.ok_or(())?;
                    if server.contains(['/', '\\']) {
                        return Err(());
                    }
                }
                literal.is_some() && attached.is_none() && self.takes_long_value(name, args)
            } else if let Some(short) = value.strip_prefix('-').filter(|short| !short.is_empty()) {
                self.check_short(short, literal.is_some(), &mut args, fallback)?
            } else {
                false
            };
            if consumes_next {
                // An unquoted unknown operand could disappear or produce more
                // than one word, exposing a later option to Git's parser.
                scalar(args, 0)?;
                args = &args[1..];
            }
        }
        Ok(())
    }

    fn takes_long_value(&self, name: &str, args: Words<'_>) -> bool {
        if self.value_long.contains(&name) {
            return true;
        }
        // A prefix can also match an option outside the table. Don't skip a
        // potential option as its operand unless we know the exact spelling.
        args.first()
            .and_then(|arg| arg.as_deref())
            .is_some_and(|arg| !arg.starts_with('-'))
            && self
                .value_long
                .iter()
                .filter(|flag| flag.starts_with(name))
                .count()
                == 1
    }

    fn check_short<'a>(
        &self,
        short: &'a str,
        literal: bool,
        args: &mut Words<'a>,
        fallback: bool,
    ) -> Known<bool> {
        if self.exact_short {
            return if !self.code_short.is_empty()
                && (!literal || short.len() == 1 && self.code_short.contains(short))
            {
                Err(())
            } else {
                Ok(false)
            };
        }
        for (index, flag) in short.char_indices() {
            if self.code_short.contains(flag)
                || (fallback && TABLE.iter().any(|(_, row)| row.code_short.contains(flag)))
            {
                return Err(());
            }
            if flag == 'c' && (self.config || fallback) {
                let tail = &short[index + flag.len_utf8()..];
                let attached = (!tail.is_empty() || !literal).then_some((tail, literal));
                check_clone_config(args, attached)?;
                return Ok(false);
            }
            if self.value_short.contains(flag) {
                let attached = index + flag.len_utf8() < short.len();
                return if attached || literal {
                    Ok(!attached)
                } else {
                    Err(())
                };
            }
        }
        if literal || (self.code_short.is_empty() && !self.config && !fallback) {
            Ok(false)
        } else {
            Err(())
        }
    }
}

fn check_clone_config<'a>(args: &mut Words<'a>, attached: Option<(&'a str, bool)>) -> Known<()> {
    let (pair, _) = git_config_value(args, attached)?;
    let (key, _) = pair.split_once('=').ok_or(())?;
    // Unlike the global -c, clone persists these values in the repository.
    config::check_key(key)
}

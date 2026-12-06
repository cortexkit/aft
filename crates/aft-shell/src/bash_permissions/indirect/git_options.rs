use super::{scalar, word, Known, Words};

/// Refuse the documented forms that hand a program or script to another process.
pub(super) fn check(subcommand: &str, args: Words<'_>) -> Known<()> {
    let parse_options = match subcommand {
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
        "rebase" => Options {
            code_short: "x",
            code_long: &["exec"],
            value_short: "CX",
            value_long: &["onto", "strategy", "strategy-option"],
            ..Options::default()
        },
        "difftool" => Options {
            code_short: "xt",
            code_long: &["extcmd", "tool"],
            ..Options::default()
        },
        "mergetool" => Options {
            code_short: "t",
            code_long: &["tool"],
            exact: true,
            ..Options::default()
        },
        "grep" => Options {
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
            stop_at_operand: true,
            ..Options::default()
        },
        "filter-branch" => Options {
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
            exact: true,
            ..Options::default()
        },
        "clone" => Options {
            code_short: "u",
            code_long: &["upload-pack"],
            value_short: "obcj",
            ..Options::default()
        },
        "fetch" | "pull" | "ls-remote" => Options {
            code_long: &["upload-pack"],
            ..Options::default()
        },
        "fetch-pack" => Options {
            code_long: &["upload-pack", "exec"],
            exact: true,
            ..Options::default()
        },
        "push" => Options {
            code_long: &["receive-pack", "exec"],
            value_short: "o",
            value_long: &["push-option"],
            ..Options::default()
        },
        "send-pack" => Options {
            code_long: &["receive-pack", "exec"],
            exact: true,
            ..Options::default()
        },
        _ => return Ok(()),
    };
    parse_options.check(args)
}

#[derive(Default)]
struct Options {
    code_short: &'static str,
    code_long: &'static [&'static str],
    value_short: &'static str,
    value_long: &'static [&'static str],
    exact: bool,
    stop_at_operand: bool,
}

impl Options {
    fn check(&self, mut args: Words<'_>) -> Known<()> {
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
                    .map_or((long, false), |(name, _)| (name, true));
                if self.code_long.iter().any(|flag| {
                    name == *flag || (!self.exact || literal.is_none()) && flag.starts_with(name)
                }) {
                    return Err(());
                }
                // Skip only documented operand boundaries. An abbreviation of
                // a value option can be ambiguous, so don't skip on that basis.
                literal.is_some() && !attached && self.value_long.contains(&name)
            } else if let Some(short) = value.strip_prefix('-').filter(|short| !short.is_empty()) {
                self.check_short(short, literal.is_some())?
            } else {
                if self.stop_at_operand {
                    break;
                }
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

    fn check_short(&self, short: &str, literal: bool) -> Known<bool> {
        if self.exact {
            return if !self.code_short.is_empty()
                && (!literal || short.len() == 1 && self.code_short.contains(short))
            {
                Err(())
            } else {
                Ok(false)
            };
        }
        for (index, flag) in short.char_indices() {
            if self.code_short.contains(flag) {
                return Err(());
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
        if literal || self.code_short.is_empty() {
            Ok(false)
        } else {
            Err(())
        }
    }
}

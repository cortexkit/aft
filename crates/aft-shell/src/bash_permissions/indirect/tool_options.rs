use super::{
    allowed_options::Options, safe_ssh_option, scalar, word, CodeFile, Delegation, Known, Words,
};

mod cargo;
mod docker;
mod runners;
mod sed;

pub(in crate::bash_permissions) use sed::written_files as sed_written_files;

pub(super) enum Model {
    Opaque,
    Commands(&'static [&'static [&'static str]]),
    Options(Options),
    Runner(runners::Runner),
    Cargo,
    Docker,
    Tar,
    Make,
    Sed,
    Sort,
    Split,
}

impl Model {
    pub(super) fn for_name(name: &str) -> Option<Self> {
        Some(match name {
            "doas" | "su" | "runuser" | "pkexec" | "unshare" | "nsenter" | "bwrap" | "ionice"
            | "chrt" | "taskset" | "prlimit" | "setpriv" | "systemd-run" | "caffeinate"
            | "arch" | "sandbox-exec" | "strace" | "ltrace" | "valgrind" | "gdb" | "xvfb-run"
            | "dbus-run-session" | "fakeroot" | "eatmydata" | "unbuffer" | "ssh-agent"
            | "script" | "expect" | "tmux" | "screen" | "at" | "entr" | "hyperfine"
            | "nix-shell" => Self::Opaque,
            "conda" => Self::Commands(&[&["list"], &["info"]]),
            "direnv" => Self::Commands(&[&["status"], &["version"]]),
            "mise" => Self::Commands(&[&["ls"], &["version"]]),
            "kubectl" => Self::Commands(&[&["get"], &["version"]]),
            "nix" => Self::Commands(&[&["flake", "show"]]),
            "docker" | "podman" => Self::Docker,
            "tar" | "gtar" | "bsdtar" => Self::Tar,
            "make" | "gmake" => Self::Make,
            "cargo" => Self::Cargo,
            "rsync" => Self::Options(RSYNC),
            "scp" => Self::Options(SCP),
            "sftp" => Self::Options(SFTP),
            "rg" => Self::Options(RG),
            "man" => Self::Options(MAN),
            "sed" | "gsed" => Self::Sed,
            "sort" | "gsort" => Self::Sort,
            "split" | "gsplit" => Self::Split,
            _ => Self::Runner(runners::Runner::for_name(name)?),
        })
    }

    pub(super) fn check(self, args: Words<'_>, result: &mut Delegation) -> Known<()> {
        match self {
            Self::Opaque => Err(()),
            Self::Commands(commands) => check_commands(args, commands),
            Self::Options(options) => options.check(args),
            Self::Runner(runner) => runner.check(args, result),
            Self::Cargo => cargo::check(args),
            Self::Docker => docker::check(args, result),
            Self::Tar => check_tar(args),
            Self::Make => check_make(args, result),
            Self::Sed => sed::check(args),
            Self::Sort => check_sort(args, result),
            Self::Split => check_split(args),
        }
    }
}

fn check_commands(args: Words<'_>, commands: &[&[&str]]) -> Known<()> {
    if args.is_empty() || matches!(word(args, 0)?, "--help" | "--version") && args.len() == 1 {
        return Ok(());
    }
    let tail = commands
        .iter()
        .find_map(|command| {
            let prefix = args.get(..command.len())?;
            prefix
                .iter()
                .zip(*command)
                .all(|(arg, name)| arg.as_deref() == Some(*name))
                .then(|| &args[command.len()..])
        })
        .ok_or(())?;
    Options::EMPTY.check(tail)
}

const TAR: Options = Options::new(
    "cruAxtvpzjJOh",
    "bCfg",
    &[
        "create",
        "append",
        "update",
        "catenate",
        "concatenate",
        "delete",
        "seek",
        "no-seek",
        "extract",
        "list",
        "verbose",
        "gzip",
        "bzip2",
        "xz",
        "dereference",
        "help",
        "version",
    ],
    &[
        "blocking-factor",
        "directory",
        "file",
        "exclude",
        "index-file",
        "listed-incremental",
        "volno-file",
    ],
);

fn check_tar(mut args: Words<'_>) -> Known<()> {
    if let Some((head, rest)) = args.split_first() {
        let first = head.as_deref().ok_or(())?;
        if !first.starts_with('-') {
            // Traditional tar syntax takes each value from a separate word,
            // even if the option letter is followed by more letters.
            args = rest;
            for flag in first.chars() {
                if TAR.values.contains(flag) {
                    scalar(args, 0)?;
                    args = &args[1..];
                } else if !TAR.switches.contains(flag) {
                    return Err(());
                }
            }
        }
    }
    TAR.check(args)
}

const MAKE: Options = Options {
    checked_short: "fC",
    checked_long: &["file", "makefile", "directory"],
    optional_long: &["jobs"],
    optional_numeric_short: "j",
    ..Options::new(
        "snBkw",
        "I",
        &[
            "silent",
            "just-print",
            "always-make",
            "keep-going",
            "print-directory",
            "help",
            "version",
        ],
        &["include-dir"],
    )
};

fn check_make(args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let mut files = Vec::new();
    let mut changes_directory = false;
    MAKE.check_operands_and_values(
        args,
        |arg| {
            // Make interprets a variable assignment even after `--`.
            (!arg.as_deref().ok_or(())?.contains('='))
                .then_some(())
                .ok_or(())
        },
        |option, value| {
            if matches!(option, "C" | "directory") {
                changes_directory = true;
            } else {
                files.push(value.to_owned());
            }
            Ok(())
        },
    )?;
    for path in files {
        result
            .code_files
            .push(CodeFile::new(path, !changes_directory)?);
    }
    Ok(())
}

const RSYNC: Options = Options::new(
    "avzrnPqhtlpcuH",
    "BfT",
    &[
        "archive",
        "verbose",
        "compress",
        "recursive",
        "dry-run",
        "progress",
        "partial",
        "delete",
        "itemize-changes",
        "help",
        "version",
    ],
    &[
        "block-size",
        "exclude",
        "exclude-from",
        "include",
        "include-from",
        "filter",
        "files-from",
        "bwlimit",
        "port",
        "log-file",
        "write-batch",
        "only-write-batch",
        "backup-dir",
        "partial-dir",
        "temp-dir",
        "compare-dest",
        "copy-dest",
        "link-dest",
    ],
);

const SCP: Options = Options {
    checked_short: "o",
    validate: |value| safe_ssh_option(value).then_some(()).ok_or(()),
    ..Options::new("346ABCpqrv", "ilP", &[], &[])
};

const SFTP: Options = Options {
    switches: "46ACpqrv",
    values: "BilPR",
    ..SCP
};

const RG: Options = Options::new(
    "ilLnNqsvwxcSFIUH0u",
    "ABCegmtTj",
    &[
        "ignore-case",
        "smart-case",
        "case-sensitive",
        "line-number",
        "no-line-number",
        "column",
        "files",
        "files-with-matches",
        "files-without-match",
        "fixed-strings",
        "word-regexp",
        "count",
        "count-matches",
        "only-matching",
        "hidden",
        "no-ignore",
        "no-heading",
        "heading",
        "json",
        "line-buffered",
        "stats",
        "invert-match",
        "multiline",
        "help",
        "version",
    ],
    &[
        "regexp",
        "file",
        "glob",
        "iglob",
        "pre-glob",
        "type",
        "type-not",
        "max-count",
        "threads",
        "after-context",
        "before-context",
        "context",
        "color",
        "max-depth",
        "replace",
        "hyperlink-format",
    ],
);

const MAN: Options = Options::new(
    "fkwVa",
    "mMs",
    &["whatis", "apropos", "where", "help", "version"],
    &["manpath", "systems", "sections"],
);

/// `sort --compress-program=PROG` (GNU and BSD, any abbreviation from
/// `--co`, the value attached or in the next word) runs `PROG` and
/// `PROG -d` on its temporary files, so `PROG` is checked as a command of
/// its own. A program name with an expansion, or a word with one that may
/// expand to the option, can't be read.
fn check_sort(args: Words<'_>, result: &mut Delegation) -> Known<()> {
    const OPTION: &str = "--compress-program";
    // Whether the long option `name` (with its dashes) spells this one.
    let names_option = |name: &str| name.starts_with("--co") && OPTION.starts_with(name);
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        let Some(text) = arg.as_deref() else {
            let prefix = arg.scalar_prefix().ok_or(())?;
            let may_be_option = match prefix.split_once('=') {
                Some((name, _)) => names_option(name),
                None => OPTION.starts_with(prefix) || names_option(prefix),
            };
            if may_be_option {
                return Err(());
            }
            continue;
        };
        if text == "--" {
            break;
        }
        if sort_takes_next(text) && index < args.len() {
            // A separate value must stay one word. If it can split, only
            // the first resulting word is consumed as the value.
            scalar(args, index)?;
            index += 1;
            continue;
        }
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (text, None),
        };
        if !names_option(name) {
            continue;
        }
        let program = match value {
            Some(value) => value,
            // Without a value sort refuses the option and runs nothing.
            None if index == args.len() => break,
            None => {
                index += 1;
                word(args, index - 1)?
            }
        };
        if program.is_empty() {
            return Err(());
        }
        let program = super::Word::from_raw(&super::quote(program), true);
        result.literal_argv(std::slice::from_ref(&program), true)?;
    }
    Ok(())
}

/// `split --filter=COMMAND` (any abbreviation from `--f`, the value
/// attached or in the next word) runs COMMAND with `$SHELL -c` for each
/// piece, which the scan doesn't read. A word with an expansion may expand
/// to that option, since GNU split reads options after operands too.
fn check_split(args: Words<'_>) -> Known<()> {
    const OPTION: &str = "--filter";
    let names_option = |name: &str| name.starts_with("--f") && OPTION.starts_with(name);
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        let Some(text) = arg.as_deref() else {
            let prefix = arg.scalar_prefix().ok_or(())?;
            let name = prefix.split_once('=').map_or(prefix, |(name, _)| name);
            if OPTION.starts_with(name) || names_option(name) {
                return Err(());
            }
            continue;
        };
        if text == "--" {
            break;
        }
        if names_option(text.split_once('=').map_or(text, |(name, _)| name)) {
            return Err(());
        }
        if split_takes_next(text) {
            index += 1;
        }
    }
    Ok(())
}

/// Whether the option word `option` takes the next word as its value.
fn split_takes_next(option: &str) -> bool {
    if let Some(long) = option.strip_prefix("--") {
        return !long.contains('=')
            && !long.is_empty()
            && [
                "lines",
                "bytes",
                "line-bytes",
                "number",
                "suffix-length",
                "additional-suffix",
                "separator",
            ]
            .iter()
            .any(|name| name.starts_with(long));
    }
    option.strip_prefix('-').is_some_and(|flags| {
        let mut flags = flags.chars();
        flags.find(|flag| "abClnt".contains(*flag)).is_some() && flags.as_str().is_empty()
    })
}

fn sort_takes_next(option: &str) -> bool {
    if let Some(long) = option.strip_prefix("--") {
        // Required arguments only; --check's optional mode is attached.
        return matches!(
            long,
            "batch-size"
                | "buffer-size"
                | "field-separator"
                | "files0-from"
                | "key"
                | "output"
                | "parallel"
                | "random-source"
                | "sort"
                | "temporary-directory"
        );
    }
    option.strip_prefix('-').is_some_and(|flags| {
        // The first short option that takes a value ends the bundle. Any
        // remaining characters are its attached value, not more flags.
        let mut flags = flags.chars();
        flags.find(|flag| "kotTS".contains(*flag)).is_some() && flags.as_str().is_empty()
    })
}

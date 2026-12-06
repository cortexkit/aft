use super::{safe_ssh_option, Delegation, Known, Words};
use crate::bash_parse::decode_literal_prefix;

mod runners;
mod sed;

pub(super) enum Model {
    Opaque,
    Commands(&'static [&'static str]),
    Options(&'static Options),
    Runner(runners::Runner),
    Cargo,
    Sed,
}

impl Model {
    pub(super) fn for_name(name: &str) -> Option<Self> {
        Some(match name {
            "doas" | "su" | "runuser" | "pkexec" | "unshare" | "nsenter" | "ionice" | "chrt"
            | "taskset" | "prlimit" | "setpriv" | "systemd-run" | "caffeinate" | "arch"
            | "sandbox-exec" | "strace" | "ltrace" | "valgrind" | "gdb" | "xvfb-run"
            | "dbus-run-session" | "fakeroot" | "eatmydata" | "unbuffer" | "ssh-agent"
            | "script" | "expect" | "tmux" | "screen" | "at" | "entr" | "hyperfine"
            | "nix-shell" => Self::Opaque,
            "conda" => Self::Commands(&["run"]),
            "direnv" | "mise" | "kubectl" => Self::Commands(&["exec"]),
            "nix" => Self::Commands(&["develop"]),
            "docker" => Self::Commands(&["run", "exec"]),
            "tar" => Self::Options(&TAR),
            "make" => Self::Options(&MAKE),
            "cargo" => Self::Cargo,
            "rsync" => Self::Options(&RSYNC),
            "scp" => Self::Options(&SCP),
            "sftp" => Self::Options(&SFTP),
            "rg" => Self::Options(&RG),
            "man" => Self::Options(&MAN),
            "sed" => Self::Sed,
            _ => Self::Runner(runners::Runner::for_name(name)?),
        })
    }

    pub(super) fn check(self, args: Words<'_>, result: &mut Delegation) -> Known<()> {
        match self {
            Self::Opaque => Err(()),
            Self::Commands(commands) => check_commands(args, commands),
            Self::Options(options) => options.check(args),
            Self::Runner(runner) => runner.check(args, result),
            Self::Cargo if args.first().and_then(|arg| arg.as_deref()) == Some("nextest") => {
                CARGO_NEXTEST.check(args)
            }
            Self::Cargo => CARGO.check(args),
            Self::Sed => sed::check(args),
        }
    }
}

fn check_commands(args: Words<'_>, opaque: &[&str]) -> Known<()> {
    // Global options can precede the subcommand. Without knowing how many
    // values they consume, a matching word could be the subcommand or a value.
    for arg in args {
        if opaque.contains(&arg.as_deref().ok_or(())?) {
            return Err(());
        }
    }
    Ok(())
}

pub(super) struct Options {
    code_short: &'static str,
    code_long: &'static [&'static str],
    value_short: &'static str,
    value_long: &'static [&'static str],
    prefixes: bool,
    package_config: bool,
    tar_traditional: bool,
    assignment: bool,
    ssh_config: bool,
}

const EMPTY: Options = Options {
    code_short: "",
    code_long: &[],
    value_short: "",
    value_long: &[],
    prefixes: false,
    package_config: false,
    tar_traditional: false,
    assignment: false,
    ssh_config: false,
};

const TAR: Options = Options {
    code_short: "IF",
    code_long: &[
        "to-command",
        "use-compress-program",
        "checkpoint-action",
        "info-script",
        "new-volume-script",
        "rsh-command",
    ],
    value_short: "bCfHKLNTVXg",
    value_long: &["file", "directory", "files-from", "exclude-from", "exclude"],
    prefixes: true,
    tar_traditional: true,
    ..EMPTY
};

const MAKE: Options = Options {
    code_short: "E",
    code_long: &["eval"],
    value_short: "CfIoW",
    value_long: &[
        "directory",
        "file",
        "makefile",
        "include-dir",
        "old-file",
        "assume-old",
        "what-if",
        "new-file",
        "assume-new",
    ],
    prefixes: true,
    assignment: true,
    ..EMPTY
};

const CARGO: Options = Options {
    code_long: &["config"],
    value_short: "pZ",
    value_long: &[
        "color",
        "manifest-path",
        "target-dir",
        "target",
        "package",
        "jobs",
        "features",
        "profile",
    ],
    ..EMPTY
};

const CARGO_NEXTEST: Options = Options {
    value_short: "pZE",
    ..CARGO
};

const PACKAGE: Options = Options {
    code_long: &["script-shell", "node-options"],
    package_config: true,
    ..EMPTY
};

const RSYNC: Options = Options {
    code_short: "e",
    code_long: &["rsh", "rsync-path"],
    value_short: "BfMT",
    value_long: &[
        "exclude",
        "exclude-from",
        "include",
        "include-from",
        "filter",
        "files-from",
        "bwlimit",
        "port",
    ],
    prefixes: true,
    ..EMPTY
};

const SCP: Options = Options {
    code_short: "SDF",
    value_short: "cilJPX",
    ssh_config: true,
    ..EMPTY
};

const SFTP: Options = Options {
    value_short: "BbciJlPRsX",
    ..SCP
};

const RG: Options = Options {
    code_long: &["pre"],
    value_short: "ABCefgMmtTj",
    value_long: &[
        "regexp",
        "file",
        "glob",
        "iglob",
        "pre-glob",
        "type",
        "type-not",
        "max-count",
        "threads",
    ],
    ..EMPTY
};

const MAN: Options = Options {
    code_short: "PH",
    code_long: &["pager", "html"],
    value_short: "CEmMSrs",
    value_long: &[
        "config-file",
        "encoding",
        "locale",
        "manpath",
        "systems",
        "sections",
        "prompt",
    ],
    prefixes: true,
    ..EMPTY
};

impl Options {
    fn check(&self, mut args: Words<'_>) -> Known<()> {
        if self.tar_traditional {
            if let Some(first) = args
                .first()
                .and_then(|arg| arg.as_deref())
                .filter(|first| !first.starts_with('-'))
            {
                // In `tar cvf archive`, all letters in the first word are
                // switches. Consume known operands before looking for `--`.
                args = &args[1..];
                for flag in first.chars() {
                    match flag {
                        'b' | 'f' => {
                            args = args.get(1..).ok_or(())?;
                        }
                        'c' | 'x' | 't' | 'v' | 'p' | 'z' | 'j' | 'J' | 'O' => {}
                        _ => return Err(()),
                    }
                }
            }
        }
        let mut flags = true;
        while let Some((arg, rest)) = args.split_first() {
            args = rest;
            if !flags && !self.assignment {
                break;
            }
            let literal = arg.as_deref();
            // Report the spelling already present in the resource. Check any
            // visible option prefix without trying to resolve the expansion.
            let prefix;
            let value = if let Some(value) = literal {
                value
            } else {
                prefix = decode_literal_prefix(&arg.raw);
                &prefix
            };
            if flags && value == "--" && literal.is_some() {
                flags = false;
            } else if flags && value.starts_with("--") {
                let long = &value[2..];
                let (name, attached) = long
                    .split_once('=')
                    .map_or((long, false), |(name, _)| (name, true));
                if self.code_long.contains(&name)
                    || self.prefixes
                        && (literal.is_some() || attached)
                        && !(self.tar_traditional && name == "checkpoint")
                        && self.code_long.iter().any(|flag| flag.starts_with(name))
                    || self.package_config && name.starts_with("config.")
                {
                    return Err(());
                }
                if literal.is_some() && !attached && self.value_long.contains(&name) {
                    args = args.get(1..).ok_or(())?;
                }
            } else if let Some(short) = value.strip_prefix('-').filter(|s| flags && !s.is_empty()) {
                self.check_short(short, literal.is_some(), &mut args)?;
            } else if self.assignment && value.contains('=') {
                // A make variable command-line assignment is an option even
                // after `--`. It can supply commands used by the build rules.
                return Err(());
            }
        }
        Ok(())
    }

    fn check_short(&self, short: &str, literal: bool, args: &mut Words<'_>) -> Known<()> {
        for (index, flag) in short.char_indices() {
            if self.code_short.contains(flag) {
                return Err(());
            }
            let tail = &short[index + flag.len_utf8()..];
            if flag == 'o' && self.ssh_config {
                let value = if !literal {
                    return Err(());
                } else if tail.is_empty() {
                    let (arg, rest) = args.split_first().ok_or(())?;
                    *args = rest;
                    arg.as_deref().ok_or(())?
                } else {
                    tail
                };
                if !safe_ssh_option(value) {
                    return Err(());
                }
                break;
            }
            if self.value_short.contains(flag) {
                if literal && tail.is_empty() {
                    *args = args.get(1..).ok_or(())?;
                }
                break;
            }
        }
        Ok(())
    }
}

use super::super::{has, help, options, word, Delegation, Flags, Known, Words};
use super::PACKAGE;

#[derive(Clone, Copy)]
pub(in super::super) enum Runner {
    Npx,
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Bunx,
    Uv,
    Uvx,
    Pipx,
    Poetry,
}

impl Runner {
    pub(super) fn for_name(name: &str) -> Option<Self> {
        Some(match name {
            "npx" => Self::Npx,
            "npm" => Self::Npm,
            "pnpm" => Self::Pnpm,
            "yarn" => Self::Yarn,
            "bun" => Self::Bun,
            "bunx" => Self::Bunx,
            "uv" => Self::Uv,
            "uvx" => Self::Uvx,
            "pipx" => Self::Pipx,
            "poetry" => Self::Poetry,
            _ => return None,
        })
    }

    pub(super) fn check(self, mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
        let all_args = args;
        let mut flags = self.prefix().take(&mut args)?;
        let format = match self {
            Self::Npx | Self::Bunx | Self::Uvx => Format::Package,
            _ => {
                if args.is_empty() {
                    return Ok(());
                }
                let command = word(args, 0)?;
                args = &args[1..];
                let (prefix, format) = match (self, command) {
                    (Self::Npm, "exec" | "x") => (NPM, Format::AfterSeparator),
                    (Self::Pnpm, "exec") => (PNPM, Format::Command),
                    (Self::Pnpm, "dlx") => (PNPM, Format::Package),
                    (Self::Yarn, "exec") => (EMPTY, Format::Command),
                    (Self::Yarn, "dlx") => (YARN_DLX, Format::Package),
                    (Self::Bun, "x") => (BUNX, Format::Package),
                    (Self::Uv, "run") => (UV_RUN, Format::Command),
                    (Self::Uv, "tool") => {
                        flags.extend(UV_GLOBAL.take(&mut args)?);
                        if word(args, 0)? != "run" {
                            return Ok(());
                        }
                        args = &args[1..];
                        (UVX, Format::Package)
                    }
                    (Self::Pipx, "run") => (PIPX_RUN, Format::Package),
                    (Self::Poetry, "run") => (EMPTY, Format::Command),
                    (Self::Npm | Self::Pnpm, _) => return PACKAGE.check(all_args),
                    _ => return Ok(()),
                };
                let target_flags = prefix.take(&mut args)?;
                if matches!(format, Format::AfterSeparator) && !has(&target_flags, "--") {
                    return if args.is_empty() && help(&target_flags) {
                        Ok(())
                    } else {
                        Err(())
                    };
                }
                flags.extend(target_flags);
                format
            }
        };
        if args.is_empty() && (help(&flags) || has(&flags, "h") || has(&flags, "V")) {
            return Ok(());
        }
        let target = word(args, 0)?;
        if target.is_empty() || target.starts_with('-') {
            return Err(());
        }
        if !matches!(format, Format::Command)
            && !["package", "p", "from", "spec"]
                .iter()
                .any(|flag| has(&flags, flag))
            && target.contains(['@', '/', '\\', ':'])
        {
            // A version, URL, or path can select a package without naming the
            // executable it supplies. Don't invent a command from the spec.
            return Err(());
        }
        let same_directory = ![
            "C",
            "directory",
            "dir",
            "cwd",
            "r",
            "recursive",
            "filter",
            "workspace",
            "workspaces",
        ]
        .iter()
        .any(|flag| has(&flags, flag));
        result.argv(args, same_directory)
    }

    fn prefix(self) -> Prefix {
        match self {
            Self::Npx => Prefix {
                short_values: "p",
                ..NPM
            },
            Self::Npm => NPM,
            Self::Pnpm => PNPM,
            Self::Yarn | Self::Bun => Prefix {
                values: &["cwd"],
                ..EMPTY
            },
            Self::Bunx => BUNX,
            Self::Uv => UV_GLOBAL,
            Self::Uvx => UVX,
            Self::Pipx => Prefix {
                switches: "qv",
                ..EMPTY
            },
            Self::Poetry => Prefix {
                switches: "qvnVh",
                short_values: "CP",
                flags: &[
                    "quiet",
                    "verbose",
                    "no-interaction",
                    "no-plugins",
                    "no-cache",
                    "help",
                    "version",
                ],
                values: &["directory", "project"],
            },
        }
    }
}

enum Format {
    Command,
    Package,
    AfterSeparator,
}

#[derive(Clone, Copy)]
struct Prefix {
    switches: &'static str,
    short_values: &'static str,
    flags: &'static [&'static str],
    values: &'static [&'static str],
}

impl Prefix {
    fn take<'a>(self, args: &mut Words<'a>) -> Known<Flags<'a>> {
        options(
            args,
            self.switches,
            self.short_values,
            self.flags,
            self.values,
        )
    }
}

const EMPTY: Prefix = Prefix {
    switches: "hV",
    short_values: "",
    flags: &["help", "version"],
    values: &[],
};

const NPM: Prefix = Prefix {
    switches: "yqhv",
    short_values: "",
    flags: &[
        "yes",
        "no",
        "no-install",
        "quiet",
        "silent",
        "help",
        "version",
        "workspaces",
    ],
    values: &["package", "workspace", "loglevel"],
};

const PNPM: Prefix = Prefix {
    switches: "rshv",
    short_values: "C",
    flags: &[
        "recursive",
        "silent",
        "parallel",
        "no-reporter-hide-prefix",
        "report-summary",
        "help",
        "version",
    ],
    values: &["dir", "filter", "resume-from", "package"],
};

const YARN_DLX: Prefix = Prefix {
    switches: "qh",
    short_values: "p",
    flags: &["quiet", "help"],
    values: &["package"],
};

const BUNX: Prefix = Prefix {
    switches: "hV",
    short_values: "p",
    flags: &["bun", "verbose", "no-install", "help", "version"],
    values: &["package", "cwd"],
};

const UV_GLOBAL: Prefix = Prefix {
    switches: "qvhV",
    short_values: "",
    flags: &[
        "quiet",
        "verbose",
        "no-progress",
        "offline",
        "no-cache",
        "help",
        "version",
    ],
    values: &["directory", "project", "cache-dir"],
};

const UV_RUN: Prefix = Prefix {
    flags: &[
        "quiet",
        "verbose",
        "no-progress",
        "offline",
        "no-cache",
        "locked",
        "frozen",
        "no-sync",
        "isolated",
        "help",
        "version",
    ],
    values: &[
        "directory",
        "project",
        "cache-dir",
        "with",
        "with-editable",
        "with-requirements",
    ],
    ..UV_GLOBAL
};

const UVX: Prefix = Prefix {
    values: &[
        "directory",
        "project",
        "cache-dir",
        "with",
        "with-editable",
        "with-requirements",
        "from",
    ],
    ..UV_GLOBAL
};

const PIPX_RUN: Prefix = Prefix {
    switches: "qvh",
    flags: &["quiet", "verbose", "no-cache", "help"],
    values: &["spec"],
    ..EMPTY
};

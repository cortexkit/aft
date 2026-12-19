use super::super::{
    allowed_options::Options, has, help, options, word, Delegation, Flags, Known, ShellSyntax,
    Words,
};

#[derive(Clone, Copy)]
pub(in super::super) enum Runner {
    Npx,
    Npm,
    Pnpm,
    Pnpx,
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
            "pnpx" => Self::Pnpx,
            "yarn" | "yarnpkg" => Self::Yarn,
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
        let mut flags = self.prefix().take(&mut args)?;
        let format = match self {
            Self::Npx | Self::Pnpx | Self::Bunx | Self::Uvx => Format::Package,
            _ => {
                if has(&flags, "--") {
                    return Err(());
                }
                if args.is_empty() {
                    return Ok(());
                }
                let command = word(args, 0)?;
                args = &args[1..];
                let (prefix, format) = match (self, command) {
                    (Self::Npm, "exec" | "x") => (NPM, Format::AfterSeparator),
                    (Self::Pnpm, "exec") => (PNPM, Format::Command),
                    (Self::Pnpm, "dlx") => (PNPM, Format::Package),
                    (Self::Yarn, "dlx") => (YARN_DLX, Format::Package),
                    (Self::Bun, "x") => (BUNX, Format::Package),
                    (Self::Bun, "run") => (WITH_CWD, Format::Command),
                    (Self::Bun, "exec") => (EMPTY, Format::Shell),
                    (Self::Uv, "run") => (UV_RUN, Format::Command),
                    (Self::Uv, "tool") => {
                        let tool_flags = UV_GLOBAL.take(&mut args)?;
                        if has(&tool_flags, "--") {
                            return Err(());
                        }
                        flags.extend(tool_flags);
                        match word(args, 0)? {
                            "run" => {}
                            "list" => return INFO.check(&args[1..]),
                            _ => return Err(()),
                        };
                        args = &args[1..];
                        (UVX, Format::Package)
                    }
                    (Self::Pipx, "run") => (PIPX_RUN, Format::Package),
                    (Self::Poetry, "run") => (EMPTY, Format::Command),
                    _ => return self.check_command(command, args),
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
        if matches!(format, Format::Shell) {
            let [script] = args else {
                return Err(());
            };
            let script = script.as_deref().ok_or(())?;
            if script.contains("<<") {
                return Err(());
            }
            result.code_with_tail(
                script.to_owned(),
                same_directory,
                false,
                Some(ShellSyntax::Bun),
            );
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
        result.argv(args, same_directory)
    }

    fn check_command(self, command: &str, args: Words<'_>) -> Known<()> {
        // These forms do not supply a separate executable or inline script.
        // Unknown actions still fail closed, including Yarn's shell form.
        match (self, command) {
            (Self::Npm, "run" | "run-script" | "test" | "t") => npm_options(SCRIPT).check(args),
            (Self::Npm, "install" | "ci" | "i") => npm_options(INSTALL).check(args),
            (Self::Pnpm, "run" | "run-script") => SCRIPT.check(args),
            (Self::Pnpm | Self::Yarn | Self::Bun, "install") => INSTALL.check(args),
            (Self::Npm, "pack") => npm_options(PACK).check(args),
            (Self::Npm, "list" | "ls" | "view" | "outdated") => npm_options(INFO).check(args),
            (Self::Npm, "config") if matches!(word(args, 0)?, "get" | "list") => {
                npm_options(INFO).check(&args[1..])
            }
            (Self::Pnpm | Self::Pipx, "list") | (Self::Poetry, "show") => INFO.check(args),
            (Self::Uv, "pip") if matches!(word(args, 0)?, "list" | "show" | "freeze") => {
                INFO.check(&args[1..])
            }
            (Self::Bun, "build") => BUN_BUILD.check(args),
            (Self::Bun, "test") => BUN_TEST.check(args),
            // Model relative source paths with a directory component, not URLs.
            (Self::Bun, path)
                if path.contains('/')
                    && (path.starts_with(['.', '/']) || !path.contains(':'))
                    && [".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx"]
                        .iter()
                        .any(|suffix| path.ends_with(suffix)) =>
            {
                Ok(())
            }
            _ => Err(()),
        }
    }

    fn prefix(self) -> Prefix {
        match self {
            Self::Npx => Prefix {
                short_values: "p",
                ..NPM
            },
            Self::Npm => NPM,
            Self::Pnpm | Self::Pnpx => PNPM,
            Self::Yarn | Self::Bun => WITH_CWD,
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

fn npm_options(options: Options) -> Options {
    Options {
        refuse_boolean_values: true,
        ..options
    }
}

enum Format {
    Command,
    Package,
    AfterSeparator,
    Shell,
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

const WITH_CWD: Prefix = Prefix {
    values: &["cwd"],
    ..EMPTY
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

const SCRIPT: Options = Options::new("sh", "", &["silent", "help", "if-present"], &[]);
const INSTALL: Options = Options::new(
    "sh",
    "",
    &[
        "silent",
        "help",
        "ignore-scripts",
        "frozen-lockfile",
        "immutable",
    ],
    &[],
);
const INFO: Options = Options::new(
    "sh",
    "",
    &["silent", "help", "json", "long", "parseable"],
    &[],
);
const PACK: Options = Options::new(
    "sh",
    "",
    &["silent", "help", "json", "dry-run", "ignore-scripts"],
    &[],
);
const BUN_BUILD: Options = Options::new(
    "h",
    "",
    &["help", "minify", "splitting"],
    &["outdir", "outfile", "target", "format"],
);
const BUN_TEST: Options = Options::new(
    "h",
    "t",
    &["help", "bail"],
    &["test-name-pattern", "timeout"],
);

use super::Invocation;

#[derive(Clone, Copy, Debug)]
pub enum Subcommand {
    Exact(&'static str),
    Prefix(&'static str),
    Sequence(&'static [&'static str]),
}

impl Subcommand {
    fn matches(self, args: &[impl AsRef<str>]) -> bool {
        let Some(first) = args.first().map(AsRef::as_ref) else {
            return false;
        };
        match self {
            Self::Exact(word) => first == word,
            Self::Prefix(prefix) => first.starts_with(prefix),
            Self::Sequence(words) => {
                args.len() >= words.len()
                    && args
                        .iter()
                        .zip(words)
                        .all(|(arg, word)| arg.as_ref() == *word)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Only {
    Subcommands(&'static [Subcommand]),
    CodesignWithIdentity,
    SopsDecrypt,
    AgeDecrypt,
}

#[derive(Clone, Copy, Debug)]
pub enum CallRule {
    All,
    Only(Only),
    Except(&'static [Subcommand]),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalOptions {
    pub switches: &'static [&'static str],
    pub with_value: &'static [&'static str],
    pub rustup_toolchain: bool,
    pub yarn_namespace: bool,
}

impl GlobalOptions {
    pub const NONE: Self = Self {
        switches: &[],
        with_value: &[],
        rustup_toolchain: false,
        yarn_namespace: false,
    };

    fn option_words(self, args: &[impl AsRef<str>]) -> Option<usize> {
        let arg = args.first()?.as_ref();
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, false), |(key, _)| (key, true));
        if self.switches.contains(&key) {
            return Some(1);
        }
        if self.with_value.contains(&key) {
            return if inline || args.len() > 1 {
                Some(if inline { 1 } else { 2 })
            } else {
                None
            };
        }
        if let Some(shorts) = arg
            .strip_prefix('-')
            .filter(|s| !s.starts_with('-') && !s.is_empty())
        {
            for (offset, short) in shorts.char_indices() {
                let end = 1 + offset + short.len_utf8();
                let mut utf8 = [0; 4];
                let letter: &str = short.encode_utf8(&mut utf8);
                let is_short = |candidate: &&str| candidate.strip_prefix('-') == Some(letter);
                if self.with_value.iter().any(is_short) {
                    return if end < arg.len() {
                        Some(1)
                    } else if args.len() > 1 {
                        Some(2)
                    } else {
                        None
                    };
                }
                if !self.switches.iter().any(is_short) {
                    return None;
                }
            }
            return Some(1);
        }
        None
    }

    /// `None` means an unknown option, not that the call has no subcommand.
    fn command<'a, A: AsRef<str>>(self, mut args: &'a [A]) -> Option<&'a [A]> {
        if self.rustup_toolchain
            && args.first().is_some_and(|arg| {
                arg.as_ref()
                    .strip_prefix('+')
                    .is_some_and(|toolchain| !toolchain.is_empty())
            })
        {
            args = &args[1..];
        }
        while let Some(first) = args.first().map(AsRef::as_ref) {
            args = match first {
                "--" => return Some(&args[1..]),
                "npm" if self.yarn_namespace => &args[1..],
                "workspace" if self.yarn_namespace => args.get(2..).unwrap_or_default(),
                option if option.starts_with('-') && option != "-" => {
                    &args[self.option_words(args)?..]
                }
                _ => return Some(args),
            };
        }
        Some(args)
    }

    pub(super) fn has_command(self, args: &[impl AsRef<str>]) -> bool {
        self.command(args).is_none_or(|words| !words.is_empty())
    }
}

/// Also used for names added by the user, which do not have a program row.
pub fn harmless_call(args: &[impl AsRef<str>], has_sockets: bool) -> bool {
    let Some(first) = args.first().map(AsRef::as_ref) else {
        return false;
    };
    if args.len() == 1 {
        return matches!(first, "--version" | "-V" | "--help" | "-h" | "help")
            || (first == "version" && !has_sockets)
            || completion_command(first);
    }
    completion_command(first)
        && args.len() == 2
        && matches!(
            args[1].as_ref(),
            "bash" | "zsh" | "fish" | "sh" | "elvish" | "powershell" | "pwsh" | "nushell"
        )
}

fn completion_command(word: &str) -> bool {
    matches!(
        word,
        "completion" | "completions" | "shell-completion" | "generate-completions"
    )
}

fn matches_any(rules: &[Subcommand], args: &[impl AsRef<str>]) -> bool {
    rules.iter().any(|rule| rule.matches(args))
}

fn matches_somewhere(rules: &[Subcommand], args: &[impl AsRef<str>]) -> bool {
    (0..args.len()).any(|start| matches_any(rules, &args[start..]))
}

impl Invocation {
    pub(super) fn is_sign_in(&self, args: &[impl AsRef<str>]) -> bool {
        if self.sign_in.is_empty() {
            return false;
        }
        self.global_options.command(args).map_or_else(
            || matches_somewhere(self.sign_in, args),
            |words| matches_any(self.sign_in, words),
        )
    }
}

impl CallRule {
    pub(super) fn asks(self, call: &Invocation, args: &[impl AsRef<str>]) -> bool {
        match self {
            Self::All => true,
            Self::Except(rules) => call
                .global_options
                .command(args)
                .is_none_or(|words| !matches_any(rules, words)),
            Self::Only(Only::Subcommands(rules)) => call.global_options.command(args).map_or_else(
                || matches_somewhere(rules, args),
                |words| matches_any(rules, words),
            ),
            Self::Only(Only::CodesignWithIdentity) => {
                codesign_uses_identity(call.global_options, args)
            }
            Self::Only(Only::SopsDecrypt) => sops_decrypts(call.global_options, args),
            Self::Only(Only::AgeDecrypt) => age_decrypts(call.global_options, args),
        }
    }
}

fn codesign_uses_identity(options: GlobalOptions, mut args: &[impl AsRef<str>]) -> bool {
    while let Some(arg) = args.first().map(AsRef::as_ref) {
        if arg == "--" {
            break;
        }
        let sign = if arg == "--sign" {
            Some(None)
        } else if let Some(identity) = arg.strip_prefix("--sign=") {
            Some(Some(identity))
        } else if let Some(flags) = arg.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            // A value-taking short flag consumes the rest of the group, so
            // e.g. `-iScript` has no `s` option in it.
            flags.char_indices().find_map(|(i, flag)| {
                let preceding = &flags[..i];
                (flag == 's'
                    && !preceding
                        .chars()
                        .any(|flag| matches!(flag, 'i' | 'o' | 'r' | 'P' | 'R')))
                .then(|| flags.get(i + 1..).filter(|tail| !tail.is_empty()))
            })
        } else {
            None
        };
        let step = if let Some(inline) = sign {
            let identity = inline.or_else(|| args.get(1).map(AsRef::as_ref));
            if identity.is_some_and(|identity| identity != "-" && !identity.is_empty()) {
                return true;
            }
            if inline.is_none() && args.len() > 1 {
                2
            } else {
                1
            }
        } else {
            options.option_words(args).unwrap_or(1)
        };
        args = &args[step..];
    }
    false
}

fn sops_decrypts(options: GlobalOptions, mut args: &[impl AsRef<str>]) -> bool {
    while let Some(arg) = args.first().map(AsRef::as_ref) {
        match arg {
            "--encrypt" | "-e" | "encrypt" | "filestatus" => return false,
            "--decrypt" | "-d" | "--rotate" | "-r" => return true,
            "--" => return args.len() > 1,
            // Without a mode, SOPS edits a file by decrypting it first.
            word if !word.starts_with('-') => return true,
            _ => args = &args[options.option_words(args).unwrap_or(1)..],
        }
    }
    false
}

fn age_decrypts(options: GlobalOptions, mut args: &[impl AsRef<str>]) -> bool {
    let mut decrypt = false;
    let mut encrypt = false;
    while let Some(arg) = args.first().map(AsRef::as_ref) {
        if matches!(arg, "--" | "-") || !arg.starts_with('-') {
            break;
        }
        let flag = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .unwrap_or(arg);
        let (name, value) = flag.split_once('=').unwrap_or((flag, "true"));
        let state = match name {
            "d" | "decrypt" => &mut decrypt,
            "e" | "encrypt" => &mut encrypt,
            _ => {
                args = &args[options.option_words(args).unwrap_or(1)..];
                continue;
            }
        };
        *state = match value {
            "1" | "t" | "T" | "true" | "TRUE" | "True" => true,
            "0" | "f" | "F" | "false" | "FALSE" | "False" => false,
            _ => return false,
        };
        args = &args[1..];
    }
    decrypt && !encrypt
}

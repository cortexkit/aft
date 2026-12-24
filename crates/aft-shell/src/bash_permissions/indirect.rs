//! Commands that interpret words as code or use them to launch another command.
//!
//! Only recognized command shapes are peeled. Unknown options or words at the
//! point where a launcher selects its command must not hide that command.

use super::{
    executable_case::{basename, program_name, ExecutableNames},
    indirect_word::Word,
};
use crate::bash_parse::{decode_escape_argument_word, decode_literal_word};
use std::path::{Path, PathBuf};

mod allowed_options;
mod git_options;
mod plain_options;
mod tool_options;

pub(super) use tool_options::sed_written_files;

pub(super) const MAX_DEPTH: usize = 12;

#[derive(Default)]
pub(super) struct Delegation {
    pub scripts: Vec<Script>,
    pub code_files: Vec<CodeFile>,
    pub write_dirs: Vec<String>,
    pub unreadable: bool,
    pub argv_needs_permission: bool,
    check_escape_argv: bool,
    /// Whether programs read environment names regardless of letter case,
    /// which decides how a launcher's `NAME=value` words are judged.
    environment_ignores_case: bool,
    /// Only the paths of a line that is unreadable already are read, so a
    /// `NAME=value` word that would make it unreadable is no reason to stop.
    recover_paths: bool,
    /// Whether an assignment of the launcher gives `HOME` or `PWD` a value.
    changes_directory_vars: bool,
}

pub(super) struct CodeFile {
    path: String,
    same_directory: bool,
}

impl CodeFile {
    pub(super) fn new(path: String, same_directory: bool) -> Known<Self> {
        if path.is_empty() || path == "-" {
            return Err(());
        }
        Ok(Self {
            path,
            same_directory,
        })
    }

    /// Whether the file is an ordinary file, not a stream the shell serves.
    /// `project` is the scan's project folder, when the code runs there.
    pub(super) fn is_ordinary(&self, cwd: Option<&Path>, project: Option<&Path>) -> bool {
        self.location(cwd, project).is_some()
    }

    /// The file as written, and the folder it is read from.
    pub(super) fn written<'a>(&'a self, cwd: Option<&'a Path>) -> (&'a str, Option<&'a Path>) {
        (&self.path, cwd.filter(|_| self.same_directory))
    }

    /// The file's resolved path, read from `cwd` when relative and the code
    /// runs in the launcher's folder. `None` for a stream the shell serves
    /// (below `/dev` or `/proc`) or a relative path whose folder is unknown.
    pub(super) fn location(&self, cwd: Option<&Path>, project: Option<&Path>) -> Option<PathBuf> {
        let path = Path::new(&self.path);
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else if let Some(cwd) = cwd.filter(|_| self.same_directory) {
            cwd.join(path)
        } else {
            return None;
        };
        super::path_resolution::resolve_code_file(&absolute, project)
    }
}

pub(super) struct Script {
    pub code: String,
    pub same_directory: bool,
    pub remote: bool,
    pub input_tail: bool,
    /// Whether the words the launcher adds from its input are paths the
    /// scan can't see (`find … | xargs rm`), so a command that writes them
    /// writes places the scan can't name.
    pub input_paths: bool,
    pub syntax: Option<ShellSyntax>,
    /// Only argv rendering adds quotes around `time` to avoid parsing a keyword.
    pub quoted_argv_time: bool,
    /// Whether a launcher such as `env` or `nohup` runs the code's first word
    /// as a program file. Such a launcher looks the name up in `PATH` itself,
    /// so the builtins of the shell that parsed the launcher line don't apply.
    pub runs_file: bool,
    /// The folder a launcher moves to before it runs the code (`env -C`,
    /// `sudo -D`, `chroot`), when it names one. `same_directory` is false
    /// then.
    pub folder: Option<Folder>,
    /// Whether the launcher gives the code another `HOME` or `PWD`, so a path
    /// that starts with one of them can be on another host.
    pub changes_directory_vars: bool,
}

/// A folder a launcher runs its code in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Folder {
    /// A path, read from the launcher's own folder when relative.
    Literal(String),
    /// A value the scan can't spell out, such as `"$X"`.
    Unknown,
}

impl Folder {
    /// The folder an option value names: `None` when it isn't fixed text.
    /// A leading `~` may have been a home folder the shell expanded.
    fn of(value: Option<&str>) -> Self {
        match value {
            Some(path) if !path.is_empty() && !path.starts_with('~') => {
                Self::Literal(path.to_owned())
            }
            _ => Self::Unknown,
        }
    }
}

pub(super) const QUOTED_ARGV_TIME: &str = "'time'";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShellSyntax {
    Bash,
    Bun,
    Posix,
    Zsh,
}

impl ShellSyntax {
    /// The grammar of the shell named `name`, a basename. A Windows `.exe`
    /// suffix and letter case are ignored: Git Bash runs `sh` for `SH.EXE`.
    pub(super) fn for_shell_name(name: &str) -> Self {
        match program_name(name, ExecutableNames::WINDOWS).as_ref() {
            "sh" | "dash" | "ash" | "posh" | "yash" => Self::Posix,
            "zsh" => Self::Zsh,
            _ => Self::Bash,
        }
    }
}

type Words<'a> = &'a [Word];
type Known<T> = Result<T, ()>;

impl Delegation {
    fn keep_plain_option_permission_ask(
        &mut self,
        args: Words<'_>,
        plain_options: impl FnOnce(Words<'_>) -> bool,
    ) -> bool {
        if !self.check_escape_argv {
            return false;
        }
        let Some(literal) = args
            .iter()
            .map(|arg| {
                let word = arg
                    .as_deref()
                    .map(str::to_owned)
                    .or_else(|| decode_escape_argument_word(&arg.raw).ok().flatten())?;
                Some(Word::from_literal(&word))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        if !plain_options(&literal) {
            return false;
        }
        self.argv_needs_permission = true;
        true
    }

    fn code(&mut self, code: String, same_directory: bool) {
        // An implicit launcher shell may be /bin/sh, irrespective of the host's shell.
        self.code_with_tail(code, same_directory, false, Some(ShellSyntax::Posix));
    }

    fn code_with_tail(
        &mut self,
        code: String,
        same_directory: bool,
        input_tail: bool,
        syntax: Option<ShellSyntax>,
    ) {
        // Empty actions and empty shell programs execute nothing.
        if !code.trim_matches([' ', '\t', '\n']).is_empty() {
            self.scripts.push(Script {
                code,
                same_directory,
                remote: false,
                input_tail,
                input_paths: false,
                syntax,
                quoted_argv_time: false,
                runs_file: false,
                folder: None,
                changes_directory_vars: self.changes_directory_vars,
            });
        }
    }

    fn argv(&mut self, args: Words<'_>, same_directory: bool) -> Known<()> {
        // The launcher runs a file named exec, not the shell's exec builtin.
        // Parsing its argv as shell code would check the builtin's operand
        // and miss the file the launcher actually runs.
        if args.first().and_then(Word::as_deref) == Some("exec") {
            return Err(());
        }
        self.push_argv(args, same_directory, true)
    }

    /// An argv that a shell runs as a simple command, such as the operand of
    /// the `command` builtin, so the shell's own builtins can still run it.
    fn shell_argv(&mut self, args: Words<'_>, same_directory: bool) -> Known<()> {
        self.push_argv(args, same_directory, false)
    }

    fn push_argv(&mut self, args: Words<'_>, same_directory: bool, runs_file: bool) -> Known<()> {
        if !args.is_empty() {
            // The executable must be known. Its arguments can keep their
            // shell spelling as input to the scanner, which applies the
            // target's own rules (including checks for code-bearing flags).
            let quoted_argv_time = word(args, 0)? == "time";
            let code = args
                .iter()
                .enumerate()
                .map(|(index, word)| {
                    word.as_deref().map_or_else(
                        || word.raw.clone(),
                        |value| {
                            if index > 0 {
                                quote_argument(value)
                            } else if quoted_argv_time {
                                // An argv launcher names the utility, not a
                                // reserved word in the shell parsing this copy.
                                QUOTED_ARGV_TIME.to_owned()
                            } else {
                                quote(value)
                            }
                        },
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            self.scripts.push(Script {
                code,
                same_directory,
                remote: false,
                input_tail: args.last().is_some_and(|word| word.input_placeholder),
                input_paths: false,
                syntax: None,
                quoted_argv_time,
                runs_file,
                folder: None,
                changes_directory_vars: self.changes_directory_vars,
            });
        }
        Ok(())
    }

    fn literal_argv(&mut self, args: Words<'_>, same_directory: bool) -> Known<()> {
        if args.iter().any(|arg| arg.as_deref().is_none()) {
            return Err(());
        }
        self.argv(args, same_directory)
    }

    /// Direct launchers run an executable, not shell syntax or a builtin.
    /// Reject heads a shell reparse could interpret as control flow or a
    /// directory-change builtin that the scanner skips for shell rules.
    fn executable_argv(&mut self, args: Words<'_>, same_directory: bool) -> Known<()> {
        let target = word(args, 0)?;
        if target.is_empty()
            || target.starts_with('-')
            || matches!(
                target,
                "cd" | "pushd"
                    | "popd"
                    | "if"
                    | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "while"
                    | "until"
                    | "do"
                    | "done"
                    | "case"
                    | "in"
                    | "esac"
                    | "function"
                    | "select"
                    | "coproc"
                    | "exec"
            )
        {
            return Err(());
        }
        self.argv(args, same_directory)
    }

    /// Marks the scripts pushed from index `from` on as taking paths from
    /// the launcher's input (see [`Script::input_paths`]).
    fn mark_input_paths(&mut self, from: usize) {
        for script in self.scripts.iter_mut().skip(from) {
            script.input_paths |= script.input_tail;
        }
    }

    fn mark_remote(&mut self) {
        if let Some(script) = self.scripts.last_mut() {
            script.remote = true;
        }
    }

    /// Runs `args` like [`Self::argv`], in `folder` rather than the
    /// launcher's own folder.
    fn argv_in(&mut self, args: Words<'_>, folder: Folder) -> Known<()> {
        let before = self.scripts.len();
        self.argv(args, false)?;
        if let Some(script) = self.scripts.get_mut(before) {
            script.folder = Some(folder);
        }
        Ok(())
    }
}

fn launcher_name(name: &str) -> Option<&str> {
    Some(match name {
        "gtimeout" => "timeout",
        "gnice" => "nice",
        "genv" => "env",
        "gxargs" => "xargs",
        "gstdbuf" => "stdbuf",
        "gfind" => "find",
        "bash" | "sh" | "zsh" | "env" | "nohup" | "xargs" | "find" | "timeout" | "nice"
        | "sudo" | "watch" | "time" | "stdbuf" | "setsid" | "chroot" | "flock" | "parallel"
        | "git" | "ssh" | "dash" | "ash" | "ksh" | "ksh93" | "mksh" | "pdksh" | "rbash"
        | "yash" | "posh" | "fish" | "csh" | "tcsh" | "busybox" | "command" | "jobs" | "fc" => name,
        name if tool_options::Model::for_name(name).is_some() => name,
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn inspect(
    raw: &[String],
    scalar: impl Iterator<Item = bool>,
    nested: bool,
    input_tail: bool,
    names: ExecutableNames,
    time_keyword: bool,
    check_escape_argv: bool,
    recover_paths: bool,
) -> Delegation {
    let mut result = Delegation {
        environment_ignores_case: names.environment_ignores_case(),
        check_escape_argv,
        recover_paths,
        ..Delegation::default()
    };
    let Some(head) = raw.first().and_then(|word| decode_literal_word(word)) else {
        result.unreadable = nested;
        return result;
    };
    // macOS ships executable wrappers for some shell builtins. Match those
    // by basename too, so using an explicit path does not change the model.
    let basename = program_name(basename(&head), names);
    let name = match head.as_str() {
        "exec" => "exec", // An explicit path is not the builtin.
        _ => match launcher_name(&basename) {
            Some(name) => name,
            None => return result,
        },
    };
    let mut args: Vec<_> = raw[1..]
        .iter()
        .zip(scalar.skip(1))
        .map(|(raw, scalar)| Word::from_raw(raw, scalar))
        .collect();
    if let Some(last) = args.last_mut().filter(|_| input_tail) {
        last.input_placeholder = true;
    }
    result.unreadable |= inspect_launcher(name, &args, &mut result, time_keyword).is_err();
    result
}

/// Inspect argv that another shell has already parsed. The caller supplies the
/// executable's normalized basename and passes only known literal arguments.
pub(super) fn inspect_argv(name: &str, args: &[String], names: ExecutableNames) -> Delegation {
    let mut result = Delegation {
        environment_ignores_case: names.environment_ignores_case(),
        ..Delegation::default()
    };
    if let Some(name) = launcher_name(name) {
        let args: Vec<_> = args.iter().map(|arg| Word::from_literal(arg)).collect();
        result.unreadable |= inspect_launcher(name, &args, &mut result, false).is_err();
    }
    result
}

fn inspect_launcher(
    name: &str,
    mut args: Words<'_>,
    result: &mut Delegation,
    time_keyword: bool,
) -> Known<()> {
    match name {
        "exec" => return result.executable_argv(args, true),
        "command" => {
            let target = word(args, 0)?;
            return if target == "-v" {
                Ok(())
            } else if target.is_empty() || target.starts_with('-') {
                Err(())
            } else {
                result.shell_argv(args, true)
            };
        }
        "jobs" => return allowed_options::Options::new("lnprs", "", &[], &[]).check(args),
        "fc" => {
            // Listing is read-only. Without -l, fc may edit and replay history.
            let flags = literal_options(&mut args, "lnr", "", &[], &[])?;
            if !has(&flags, "l") || args.iter().any(|arg| arg.as_deref().is_none()) {
                return Err(());
            }
        }
        "fish" | "csh" | "tcsh" => return Err(()),
        "busybox" => match word(args, 0)? {
            shell @ ("sh" | "ash") => return inspect_launcher(shell, &args[1..], result, false),
            _ => return Err(()),
        },
        "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh" | "ksh93" | "mksh" | "pdksh" | "rbash"
        | "yash" | "posh" => {
            if args
                .iter()
                .any(|arg| arg.as_deref().is_some_and(|arg| arg.starts_with('+')))
            {
                // A plus option can consume the word the minus-option parser sees as code.
                return Err(());
            }
            // Options that change how the payload is read or what its words
            // do are absent here, so the payload of a shell started with them
            // is unreadable:
            // -k places every NAME=value word in the environment, -a exports
            // every assignment, -i and -H enable alias and history expansion,
            // and -P changes where `cd` lands. `--posix` and every `-O` shell
            // option are refused for the same reason.
            let flags = literal_options(
                &mut args,
                "bcefhlmnprstuvxBC",
                "o",
                &[
                    "help",
                    "version",
                    "login",
                    "noprofile",
                    "norc",
                    "restricted",
                ],
                &[],
            )?;
            if flags
                .iter()
                .any(|(flag, value)| *flag == "o" && !value.is_some_and(inert_shell_option))
            {
                return Err(());
            }
            if !help(&flags) {
                if has(&flags, "c") {
                    // Even an empty zsh or ksh-family payload has no Bash
                    // grammar model: ksh's `nameref` and `integer`, for
                    // example, write or evaluate values in ways Bash does not.
                    if matches!(name, "zsh" | "ksh" | "ksh93" | "mksh" | "pdksh") {
                        return Err(());
                    }
                    result.code_with_tail(
                        word(args, 0)?.to_owned(),
                        true,
                        false,
                        Some(ShellSyntax::for_shell_name(name)),
                    );
                } else if has(&flags, "s") {
                    return Err(());
                } else {
                    result
                        .code_files
                        .push(CodeFile::new(word(args, 0)?.to_owned(), true)?);
                }
            }
        }
        "find" => return find(args, result),
        "git" => return git(args, result),
        "env" => return env(args, result),
        "flock" => return flock(args, result),
        "ssh" => return ssh(args, result),
        "watch" => {
            let flags = options(
                &mut args,
                "bcdDergptxhv",
                "nq",
                &[
                    "beep",
                    "color",
                    "differences",
                    "errexit",
                    "exec",
                    "no-title",
                    "precise",
                    "help",
                    "version",
                ],
                &["interval", "equexit"],
            )?;
            if !help(&flags) && !has(&flags, "h") && !has(&flags, "v") {
                if has(&flags, "x") || has(&flags, "exec") {
                    result.argv(args, true)?;
                } else {
                    result.code(join(args)?, true);
                }
            }
        }
        "parallel" => return parallel(args, result),
        _ => {
            return match tool_options::Model::for_name(name) {
                Some(model) => {
                    let checked = model.check(args, result);
                    if checked.is_err()
                        && result.keep_plain_option_permission_ask(args, |args| {
                            plain_options::build_tool(name, args)
                        })
                    {
                        // Keep the ordinary permission question for known
                        // data options, never for a literal code argument.
                        return Ok(());
                    }
                    checked
                }
                None => direct(name, args, result, time_keyword),
            };
        }
    }
    Ok(())
}

/// `-o` names that leave parsing, assignments and directory changes as the
/// scanner models them. Their short forms are the letters the launcher accepts.
fn inert_shell_option(name: &str) -> bool {
    matches!(
        name,
        "braceexpand"
            | "errexit"
            | "errtrace"
            | "functrace"
            | "hashall"
            | "ignoreeof"
            | "interactive-comments"
            | "monitor"
            | "noclobber"
            | "noexec"
            | "noglob"
            | "nolog"
            | "notify"
            | "nounset"
            | "onecmd"
            | "pipefail"
            | "privileged"
            | "verbose"
            | "xtrace"
    )
}

fn word(args: Words<'_>, index: usize) -> Known<&str> {
    args.get(index).and_then(Word::as_deref).ok_or(())
}

fn scalar(args: Words<'_>, index: usize) -> Known<&Word> {
    args.get(index).filter(|word| word.is_scalar()).ok_or(())
}

fn join(args: Words<'_>) -> Known<String> {
    Ok(args
        .iter()
        .map(|arg| arg.as_deref().ok_or(()))
        .collect::<Known<Vec<_>>>()?
        .join(" "))
}

fn bare(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-+:,@%".contains(&b))
}

pub(super) fn quote(word: &str) -> String {
    // Leave ordinary executable and subcommand names in the form deny rules
    // already see on direct invocations. All other words must stay single args.
    if bare(word) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

pub(super) fn normalized_words(raw: &[String]) -> Vec<String> {
    raw.iter()
        .enumerate()
        .map(|(index, word)| {
            decode_literal_word(word).map_or_else(
                || word.clone(),
                |value| {
                    if index > 0 {
                        quote_argument(&value)
                    } else {
                        quote(&value)
                    }
                },
            )
        })
        .collect()
}

/// Quote a word that follows the program name. An argument such as
/// `--git-dir=repo` reads the same unquoted there: an `=` after the first
/// character is literal in every shell the host may use. Users write such
/// words unquoted in rules (`git --git-dir=repo *`), and the host allows an
/// ask only when an allow rule matches every one of its patterns. The program
/// name itself keeps its quotes, because a leading `NAME=value` word would be
/// read as an assignment.
fn quote_argument(word: &str) -> String {
    let bare_with_equals = !word.starts_with('=')
        && word.contains('=')
        && word.split('=').all(|part| part.is_empty() || bare(part));
    if bare_with_equals {
        word.to_owned()
    } else {
        quote(word)
    }
}

type Flags<'a> = Vec<(&'a str, Option<&'a str>)>;

fn has(flags: &Flags<'_>, key: &str) -> bool {
    flags.iter().any(|(flag, _)| *flag == key)
}

fn help(flags: &Flags<'_>) -> bool {
    has(flags, "help") || has(flags, "version")
}

fn options<'a>(
    args: &mut Words<'a>,
    short: &str,
    values: &str,
    long: &[&str],
    long_values: &[&str],
) -> Known<Flags<'a>> {
    options_with_scalar_values(args, short, values, long, long_values, true)
}

fn literal_options<'a>(
    args: &mut Words<'a>,
    short: &str,
    values: &str,
    long: &[&str],
    long_values: &[&str],
) -> Known<Flags<'a>> {
    options_with_scalar_values(args, short, values, long, long_values, false)
}

fn options_with_scalar_values<'a>(
    args: &mut Words<'a>,
    short: &str,
    values: &str,
    long: &[&str],
    long_values: &[&str],
    allow_scalar: bool,
) -> Known<Flags<'a>> {
    let mut flags = Vec::new();
    while let Some(item) = args.first() {
        let literal = item.as_deref();
        let next = literal
            .or_else(|| allow_scalar.then(|| item.scalar_prefix()).flatten())
            .ok_or(())?;
        if next == "--" {
            if literal.is_none() {
                return Err(());
            }
            *args = &args[1..];
            flags.push(("--", None));
            break;
        }
        if !next.starts_with('-') || next == "-" {
            if literal.is_none() && (next.is_empty() || next == "-") {
                return Err(());
            }
            break;
        }
        *args = &args[1..];
        if let Some(long_flag) = next.strip_prefix("--") {
            let (flag, attached) = long_flag
                .split_once('=')
                .map_or((long_flag, None), |(flag, value)| (flag, Some(value)));
            let value = if long_values.contains(&flag) {
                if literal.is_none() {
                    // A fixed `--option=` prefix reserves its one scalar value.
                    attached.ok_or(())?;
                    None
                } else {
                    option_value(args, attached, allow_scalar)?
                }
            } else if long.contains(&flag) && attached.is_none() && literal.is_some() {
                None
            } else {
                return Err(());
            };
            flags.push((flag, value));
        } else {
            let cluster = &next[1..];
            let mut value_flag = false;
            for (index, ch) in cluster.char_indices() {
                let end = index + ch.len_utf8();
                let flag = &cluster[index..end];
                if values.contains(ch) {
                    value_flag = true;
                    let tail = &cluster[end..];
                    flags.push((
                        flag,
                        if literal.is_some() {
                            option_value(args, (!tail.is_empty()).then_some(tail), allow_scalar)?
                        } else if tail.is_empty() {
                            return Err(());
                        } else {
                            None
                        },
                    ));
                    break;
                }
                if !short.contains(ch) {
                    return Err(());
                }
                flags.push((flag, None));
            }
            if literal.is_none() && !value_flag {
                return Err(());
            }
        }
    }
    Ok(flags)
}

fn option_value<'a>(
    args: &mut Words<'a>,
    attached: Option<&'a str>,
    allow_scalar: bool,
) -> Known<Option<&'a str>> {
    if let Some(value) = attached {
        return Ok(Some(value));
    }
    let value = scalar(args, 0)?.as_deref();
    if !allow_scalar && value.is_none() {
        return Err(());
    }
    *args = &args[1..];
    Ok(value)
}

fn direct(
    name: &str,
    mut args: Words<'_>,
    result: &mut Delegation,
    time_keyword: bool,
) -> Known<()> {
    let flags = match name {
        "nohup" => options(&mut args, "", "", &["help", "version"], &[])?,
        "timeout" => options(
            &mut args,
            "v",
            "sk",
            &[
                "foreground",
                "preserve-status",
                "verbose",
                "help",
                "version",
            ],
            &["signal", "kill-after"],
        )?,
        "nice" => {
            // nice accepts the traditional -N or --N adjustment as well as -n.
            if let Some(adjustment) = args.first().and_then(Word::as_deref) {
                if adjustment.starts_with('-') && adjustment[1..].parse::<i64>().is_ok() {
                    args = &args[1..];
                }
            }
            options(&mut args, "", "n", &["help", "version"], &["adjustment"])?
        }
        "sudo" => options(
            &mut args,
            "AbEHikKlnPSsVv",
            "CDghpRrTtuU",
            &[
                "background",
                "help",
                "login",
                "non-interactive",
                "preserve-env",
                "shell",
                "version",
            ],
            &["chdir", "chroot", "group", "host", "prompt", "user"],
        )?,
        "time" if time_keyword => {
            // The keyword's own options are the exact words `-p` and then
            // `--`. Bash reads any other word, such as `-pp`, a second `-p`
            // or a quoted `'-p'`, as the name of the program to run.
            let mut flags = Flags::new();
            for option in ["-p", "--"] {
                if args.first().is_some_and(|arg| arg.raw == option) {
                    args = &args[1..];
                    flags.push((option, None));
                }
            }
            flags
        }
        // GNU and macOS time agree only on `-a`, `-p` and `-o FILE`.
        "time" => options(&mut args, "ap", "o", &[], &[])?,
        "stdbuf" => options(
            &mut args,
            "",
            "ioe",
            &["help", "version"],
            &["input", "output", "error"],
        )?,
        "setsid" => options(
            &mut args,
            "cfwVh",
            "",
            &["ctty", "fork", "wait", "help", "version"],
            &[],
        )?,
        "chroot" => literal_options(
            &mut args,
            "",
            "",
            &["skip-chdir", "help", "version"],
            &["groups", "userspec"],
        )?,
        "xargs" => options(
            &mut args,
            "0oprtx",
            "adEIJLnPs",
            &[
                "null",
                "open-tty",
                "interactive",
                "no-run-if-empty",
                "verbose",
                "exit",
                "help",
                "version",
            ],
            &[
                "arg-file",
                "delimiter",
                "eof",
                "replace",
                "max-lines",
                "max-args",
                "max-procs",
                "max-chars",
            ],
        )?,
        _ => return Err(()),
    };
    if help(&flags) || (name == "setsid" && (has(&flags, "h") || has(&flags, "V"))) {
        return Ok(());
    }
    let mut same_directory = true;
    match name {
        "time" if time_keyword && args.first().is_some_and(|arg| arg.raw == "!") => {
            // A bare `!` after the shell keyword negates the following
            // pipeline; it is not an executable name.
            return result.shell_argv(&args[1..], true);
        }
        "timeout" => {
            fixed_before_options(scalar(args, 0)?, &flags)?;
            args = &args[1..];
        }
        "chroot" => {
            let root = word(args, 0)?;
            args = &args[1..];
            // chroot with no command opens an interactive shell.
            word(args, 0)?;
            if has(&flags, "skip-chdir") {
                return result.literal_argv(args, false);
            }
            // The code may write anywhere below the new root, and starts in
            // it. Its absolute paths lead below the root too, so the root
            // itself is the folder it writes.
            let folder = Folder::of(Some(root));
            if let Folder::Literal(root) = &folder {
                result.write_dirs.push(root.clone());
            }
            if args.iter().any(|arg| arg.as_deref().is_none()) {
                return Err(());
            }
            return result.argv_in(args, folder);
        }
        "sudo" => {
            if ["s", "i", "shell", "login"]
                .iter()
                .any(|flag| has(&flags, flag))
            {
                return Err(());
            }
            if ["l", "v", "V", "K"].iter().any(|flag| has(&flags, flag)) {
                return Ok(());
            }
            while args.first().is_some_and(|arg| {
                arg.as_deref()
                    .or_else(|| arg.scalar_prefix())
                    .is_some_and(|value| value.contains('='))
            }) {
                environment_assignment(args.first().ok_or(())?, result, false)?;
                if !args.first().is_some_and(scalar_assignment) {
                    return Err(());
                }
                args = &args[1..];
            }
            same_directory = !["D", "R", "chdir", "chroot"]
                .iter()
                .any(|flag| has(&flags, flag));
            // The last of each option counts. A new root holds every path the
            // code names, so it is written as a whole, as for `chroot`.
            let last = |names: [&str; 2]| {
                flags
                    .iter()
                    .rev()
                    .find(|(flag, _)| names.contains(flag))
                    .map(|(_, value)| Folder::of(*value))
            };
            let root = last(["R", "chroot"]);
            if let Some(Folder::Literal(root)) = &root {
                result.write_dirs.push(root.clone());
            }
            if let Some(folder) = root.or_else(|| last(["D", "chdir"])) {
                return result.argv_in(args, folder);
            }
        }
        "xargs" => {
            if let Some((_, marker)) = flags
                .iter()
                .find(|(flag, _)| matches!(*flag, "I" | "J" | "replace"))
            {
                let before = result.scripts.len();
                result.argv(&replace_tail(args, marker.ok_or(())?, false)?, true)?;
                result.mark_input_paths(before);
                return Ok(());
            } else if !args.is_empty() {
                let mut target = args.to_vec();
                target.push(input_word(true));
                let before = result.scripts.len();
                result.argv(&target, true)?;
                result.mark_input_paths(before);
                return Ok(());
            }
        }
        _ => {}
    }
    if time_keyword {
        result.shell_argv(args, same_directory)
    } else {
        result.argv(args, same_directory)
    }
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(key, _)| {
        !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn scalar_assignment(arg: &Word) -> bool {
    arg.as_deref()
        .or_else(|| arg.scalar_prefix())
        .is_some_and(assignment)
}

fn environment_assignment(arg: &Word, result: &mut Delegation, relative: bool) -> Known<()> {
    let name = arg.as_deref().or_else(|| arg.scalar_prefix());
    if let Some((name, _)) = name.and_then(|word| word.split_once('=')) {
        result.changes_directory_vars |= ["HOME", "PWD"].iter().any(|var| {
            name == *var || result.environment_ignores_case && name.eq_ignore_ascii_case(var)
        });
    }
    let known = checked_assignment(arg, result, relative);
    if result.recover_paths {
        return Ok(());
    }
    known
}

fn checked_assignment(arg: &Word, result: &mut Delegation, relative: bool) -> Known<()> {
    let (name, _) = arg
        .as_deref()
        .or_else(|| arg.scalar_prefix())
        .ok_or(())?
        .split_once('=')
        .ok_or(())?;
    if super::readability::requires_checked_value(name) {
        let (_, value) = arg
            .as_deref()
            .and_then(|literal| literal.split_once('='))
            .ok_or(())?;
        if !super::readability::checked_value(name, value) {
            return Err(());
        }
        if name == "CARGO_TARGET_DIR" {
            if !relative && !Path::new(value).is_absolute() {
                return Err(());
            }
            result.write_dirs.push(value.to_owned());
        }
    } else if super::readability::protected_assignment(name, result.environment_ignores_case) {
        return Err(());
    }
    Ok(())
}

fn fixed_before_options(word: &Word, flags: &Flags<'_>) -> Known<()> {
    if !has(flags, "--")
        && word.as_deref().is_none()
        && word
            .scalar_prefix()
            .is_none_or(|prefix| prefix.is_empty() || prefix.starts_with('-'))
    {
        return Err(());
    }
    Ok(())
}

fn env(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let flags = options(
        &mut args,
        "i0v",
        "uCS",
        &["ignore-environment", "null", "debug", "help", "version"],
        &["unset", "chdir", "split-string", "argv0"],
    )?;
    if help(&flags) {
        return Ok(());
    }
    if flags.iter().any(|(flag, name)| {
        matches!(*flag, "u" | "unset") && name.is_none_or(super::locale::is_locale_name)
    }) {
        return Err(());
    }
    let mut injected = Vec::new();
    for (flag, value) in &flags {
        if !matches!(*flag, "S" | "split-string") {
            continue;
        }
        if !injected.is_empty() {
            return Err(());
        }
        // env -S does not implement shell quoting. Only peel whitespace
        // splitting when no escape, expansion, or option can change the split.
        for word in value
            .ok_or(())?
            .split([' ', '\t', '\n'])
            .filter(|word| !word.is_empty())
        {
            if !bare(word) || word.starts_with('-') {
                return Err(());
            }
            injected.push(Word::from_raw(word, true));
        }
    }
    let mut args = if !injected.is_empty() {
        injected.extend_from_slice(args);
        &injected[..]
    } else {
        args
    };
    if args.first().and_then(Word::as_deref) == Some("-") {
        args = &args[1..];
    }
    let assignments = args
        .iter()
        .take_while(|arg| {
            arg.as_deref()
                .or_else(|| arg.scalar_prefix())
                .is_some_and(|arg| arg.contains('='))
        })
        .count();
    let (assignments, args) = args.split_at(assignments);
    let same_directory = !has(&flags, "C") && !has(&flags, "chdir");
    let relative = same_directory && word(args, 0).is_ok_and(|head| basename(head) == "cargo");
    for arg in assignments {
        if result.check_escape_argv
            && arg
                .as_deref()
                .and_then(|arg| arg.split_once('='))
                .is_some_and(|(name, _)| {
                    super::readability::protected_assignment(name, result.environment_ignores_case)
                        && super::readability::escape_can_read_env_assignment(name)
                })
        {
            // A literal program environment value is visible on the card.
            // Check the delegated argv for protected paths, but preserve the
            // ordinary scanner's requirement for a shell permission answer.
            result.argv_needs_permission = true;
            continue;
        }
        environment_assignment(arg, result, relative)?;
    }
    // `env -C a -C b` moves to the last folder.
    if let Some((_, value)) = flags
        .iter()
        .rev()
        .find(|(flag, _)| matches!(*flag, "C" | "chdir"))
    {
        return result.argv_in(args, Folder::of(*value));
    }
    result.argv(args, same_directory)
}

fn find(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let mut unknown = false;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        match arg.as_deref() {
            Some(action @ ("-exec" | "-execdir" | "-ok" | "-okdir")) => {
                let end = args
                    .iter()
                    .enumerate()
                    .position(|(idx, arg)| {
                        arg.as_deref() == Some(";")
                            || (arg.as_deref() == Some("+")
                                && idx > 0
                                && args[idx - 1].as_deref() == Some("{}"))
                    })
                    .ok_or(())?;
                let target = &args[..end];
                if target.iter().any(|arg| {
                    arg.as_deref().is_none()
                        && arg.scalar_prefix().is_none_or(|prefix| {
                            prefix.is_empty() || prefix.starts_with([';', '+'])
                        })
                }) {
                    return Err(());
                }
                let action_result = word(target, 0)
                    .and_then(|head| {
                        if head.starts_with('-') {
                            Err(())
                        } else {
                            Ok(())
                        }
                    })
                    .and_then(|_| replace_tail(target, "{}", args[end].as_deref() == Some("+")))
                    .and_then(|target| result.argv(&target, matches!(action, "-exec" | "-ok")));
                unknown |= action_result.is_err() || target.iter().any(|arg| !arg.is_scalar());
                args = &args[end + 1..];
            }
            // These predicates take one operand rather than an expression.
            Some(
                "-name" | "-iname" | "-path" | "-ipath" | "-wholename" | "-iwholename" | "-regex"
                | "-iregex" | "-lname" | "-ilname" | "-type" | "-xtype" | "-maxdepth" | "-mindepth"
                | "-size" | "-user" | "-group" | "-newer" | "-mmin" | "-mtime" | "-perm"
                | "-printf" | "-fprint" | "-fprint0",
            ) => {
                unknown |= scalar(args, 0).is_err();
                args = args.get(1..).ok_or(())?;
            }
            Some("-fprintf" | "-fls") => {
                let count = if arg.as_deref() == Some("-fprintf") {
                    2
                } else {
                    1
                };
                unknown |= args
                    .get(..count)
                    .is_none_or(|args| args.iter().any(|arg| !arg.is_scalar()));
                args = args.get(count..).ok_or(())?;
            }
            None if arg.raw.starts_with("~/") && arg.is_scalar() => {}
            None => {
                unknown |= arg
                    .scalar_prefix()
                    .is_none_or(|prefix| prefix.is_empty() || prefix.starts_with(['-', '(', '!']))
            }
            Some(
                "-print" | "-print0" | "-ls" | "-prune" | "-delete" | "-quit" | "-empty" | "-true"
                | "-false" | "-readable" | "-writable" | "-executable" | "-xdev" | "-mount"
                | "-depth" | "-daystart" | "-L" | "-H" | "-P" | "-a" | "-and" | "-o" | "-or"
                | "-not" | "!" | "(" | ")" | "," | "--",
            ) => {}
            Some(value) => unknown |= value.starts_with('-'),
        }
    }
    if unknown {
        Err(())
    } else {
        Ok(())
    }
}

fn fixed_prefix<'a>(args: Words<'a>, marker: &str) -> Known<Words<'a>> {
    if let Some(index) = args
        .iter()
        .position(|arg| arg.as_deref().is_some_and(|arg| arg.contains(marker)))
    {
        // Only a separate, trailing placeholder leaves the command prefix
        // intact. A replacement in the executable or a word is not static.
        if index == 0 || index + 1 != args.len() || word(args, index)? != marker {
            return Err(());
        }
        Ok(&args[..index])
    } else {
        Ok(args)
    }
}

const SPLIT_INPUT: &str = "${AFT_LAUNCHER_ARGUMENTS[@]}";
const SCALAR_INPUT: &str = "\"$AFT_LAUNCHER_ARGUMENT\"";

pub(super) fn is_input_word(raw: &str) -> bool {
    matches!(raw, SPLIT_INPUT | SCALAR_INPUT)
}

pub(super) fn without_input_word(code: &str) -> &str {
    code.strip_suffix(SPLIT_INPUT)
        .or_else(|| code.strip_suffix(SCALAR_INPUT))
        .and_then(|prefix| prefix.strip_suffix(' '))
        .unwrap_or(code)
}

fn input_word(multiple: bool) -> Word {
    let mut word = if multiple {
        Word::from_raw(SPLIT_INPUT, false)
    } else {
        Word::from_raw(SCALAR_INPUT, true)
    };
    word.input_placeholder = true;
    word
}

fn replace_tail(args: Words<'_>, marker: &str, multiple: bool) -> Known<Vec<Word>> {
    let prefix = fixed_prefix(args, marker)?;
    let mut target = prefix.to_vec();
    if prefix.len() != args.len() {
        target.push(input_word(multiple));
    }
    Ok(target)
}

fn flock(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let flags = options(
        &mut args,
        "snxuoFhvV",
        "Ewc",
        &[
            "shared",
            "exclusive",
            "unlock",
            "nonblock",
            "close",
            "no-fork",
            "verbose",
            "help",
            "version",
            "fcntl",
        ],
        &[
            "conflict-exit-code",
            "timeout",
            "command",
            "start",
            "length",
        ],
    )?;
    if help(&flags) || has(&flags, "h") || has(&flags, "V") {
        return Ok(());
    }
    fixed_before_options(scalar(args, 0)?, &flags)?;
    let args = &args[1..];
    if let Some((_, code)) = flags
        .iter()
        .find(|(flag, _)| matches!(*flag, "c" | "command"))
    {
        result.code(code.ok_or(())?.to_owned(), true);
    } else if matches!(
        args.first().and_then(Word::as_deref),
        Some("-c" | "--command")
    ) {
        result.code(word(args, 1)?.to_owned(), true);
    } else if let Some(code) = args
        .first()
        .and_then(Word::as_deref)
        .and_then(|arg| arg.strip_prefix("--command="))
    {
        result.code(code.to_owned(), true);
    } else {
        result.argv(args, true)?;
    }
    Ok(())
}

fn parallel(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let flags = literal_options(
        &mut args,
        "0kquvX",
        "aIdjLnNS",
        &[
            "dry-run",
            "group",
            "ungroup",
            "line-buffer",
            "keep-order",
            "quote",
            "lb",
            "null",
            "help",
            "version",
        ],
        &[
            "arg-file",
            "colsep",
            "delay",
            "delimiter",
            "halt",
            "joblog",
            "jobs",
            "max-args",
            "max-lines",
            "replace",
            "results",
            "sshlogin",
            "sshloginfile",
            "timeout",
            "workdir",
        ],
    )?;
    if help(&flags) {
        return Ok(());
    }
    if let Some(end) = args
        .iter()
        .position(|arg| matches!(arg.as_deref(), Some(":::" | "::::" | ":::+" | "::::+")))
    {
        args = &args[..end];
    }
    word(args, 0)?;
    let marker = flags
        .iter()
        .find_map(|(flag, value)| matches!(*flag, "I" | "replace").then_some(*value).flatten())
        .unwrap_or("{}");
    let args = fixed_prefix(args, marker)?;
    if args
        .iter()
        .any(|arg| arg.as_deref().is_some_and(|arg| arg.contains(['{', '}'])))
    {
        return Err(());
    }
    let same_directory = !["S", "sshlogin", "sshloginfile", "workdir"]
        .iter()
        .any(|flag| has(&flags, flag));
    let before = result.scripts.len();
    if has(&flags, "q") || has(&flags, "quote") {
        let mut target = args.to_vec();
        target.push(input_word(true));
        result.argv(&target, same_directory)?;
    } else {
        result.code_with_tail(
            format!("{} {SPLIT_INPUT}", join(args)?),
            same_directory,
            true,
            Some(ShellSyntax::Posix),
        );
    }
    result.mark_input_paths(before);
    let mut explicit_hosts = flags
        .iter()
        .filter_map(|(flag, value)| {
            matches!(*flag, "S" | "sshlogin")
                .then_some(*value)
                .flatten()
        })
        .flat_map(|value| value.split(','));
    if explicit_hosts.clone().next().is_some()
        && explicit_hosts.all(|host| bare(host) && !host.contains(':') && !host.starts_with('-'))
        && !has(&flags, "sshloginfile")
    {
        result.mark_remote();
    }
    Ok(())
}

fn ssh(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    const SWITCHES: &str = "46AaCfGgKkMNnqsTtVvXxYy";
    const VALUES: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut flags = literal_options(&mut args, SWITCHES, VALUES, &[], &[])?;
    if ["V", "Q"].iter().any(|flag| has(&flags, flag)) {
        return Ok(());
    }
    word(args, 0)?; // Destination (not part of the remote command).
    args = &args[1..];
    if !has(&flags, "--") {
        // OpenSSH also parses switches immediately after the destination.
        flags.extend(literal_options(&mut args, SWITCHES, VALUES, &[], &[])?);
    }
    if ["V", "Q"].iter().any(|flag| has(&flags, flag)) {
        return Ok(());
    }
    if has(&flags, "F")
        || has(&flags, "s")
        || flags
            .iter()
            .any(|(flag, value)| *flag == "o" && !value.is_some_and(safe_ssh_option))
    {
        return Err(());
    }
    if has(&flags, "G") || has(&flags, "N") || has(&flags, "W") || has(&flags, "O") {
        return Ok(());
    }
    word(args, 0)?; // No explicit remote command means a login shell.
    result.code(join(args)?, false);
    result.mark_remote();
    Ok(())
}

fn safe_ssh_option(value: &str) -> bool {
    let key = value
        .trim_start()
        .split([' ', '\t', '='])
        .next()
        .unwrap_or_default();
    [
        "BatchMode",
        "ConnectTimeout",
        "StrictHostKeyChecking",
        "UserKnownHostsFile",
    ]
    .iter()
    .any(|safe| key.eq_ignore_ascii_case(safe))
}

fn git(mut args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let mut aliases = Vec::new();
    while let Some(item) = args.first() {
        let literal = item.as_deref().is_some();
        let next = item.as_deref().or_else(|| item.scalar_prefix()).ok_or(())?;
        if next.starts_with("--exec-path=") {
            return Err(());
        }
        if !next.starts_with('-') || next == "-" {
            // Only option operands can be opaque; the subcommand must be known.
            word(args, 0)?;
            break;
        }
        args = &args[1..];
        if let Some(attached) = next.strip_prefix("-c") {
            let attached = (!attached.is_empty() || !literal).then_some((attached, literal));
            let (pair, literal) = git_config_value(&mut args, attached)?;
            git_inert_or_alias(pair)?;
            inspect_git_alias(pair, literal, false, &mut aliases, result)?;
        } else if next == "--config-env" || next.starts_with("--config-env=") {
            let attached = next.strip_prefix("--config-env=");
            if !literal && attached.is_none() {
                return Err(());
            }
            let (pair, literal) =
                git_config_value(&mut args, attached.map(|value| (value, literal)))?;
            git_inert_or_alias(pair)?;
            inspect_git_alias(pair, literal, true, &mut aliases, result)?;
        } else if literal
            && (next == "-C"
                || ["--git-dir", "--work-tree", "--namespace", "--super-prefix"].contains(&next))
        {
            option_value(&mut args, None, true)?;
        } else if !(literal
            && [
                "--help",
                "--version",
                "-v",
                "-p",
                "-P",
                "--paginate",
                "--no-pager",
                "--bare",
                "--no-replace-objects",
                "--no-optional-locks",
                "--no-advice",
                "--literal-pathspecs",
                "--glob-pathspecs",
                "--noglob-pathspecs",
                "--icase-pathspecs",
            ]
            .contains(&next))
            && ![
                "--git-dir=",
                "--work-tree=",
                "--namespace=",
                "--super-prefix=",
                "--exec-path=",
            ]
            .iter()
            .any(|prefix| next.starts_with(prefix))
        {
            // These are informational Git invocations, not subcommands.
            if literal
                && ["--exec-path", "--html-path", "--man-path", "--info-path"].contains(&next)
            {
                return Ok(());
            }
            return Err(());
        }
    }
    if let Some(subcommand) = args.first().and_then(Word::as_deref) {
        let alias = aliases
            .iter()
            .rev()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(subcommand));
        let checked = git_options::check(subcommand, &args[1..], alias.is_some());
        if checked.is_err()
            && subcommand == "log"
            && alias.is_none()
            && result.keep_plain_option_permission_ask(&args[1..], git_options::plain_log_options)
        {
            // Keep the ordinary permission question for a literal revision
            // or line range without hiding those arguments from path checks.
            return Ok(());
        }
        checked?;
        if let Some((_, value)) = alias {
            let value = value.ok_or(())?;
            if let Some(code) = value.strip_prefix('!') {
                result.code(code.to_owned(), false);
            } else {
                // A normal Git alias uses a separate word grammar. Only
                // whitespace-separated plain words have an unambiguous parse.
                let words: Vec<_> = value.split_ascii_whitespace().collect();
                if words.is_empty()
                    || words
                        .iter()
                        .any(|word| !bare(word) || word.starts_with('-'))
                    || aliases
                        .iter()
                        .any(|(alias, _)| alias.eq_ignore_ascii_case(words[0]))
                {
                    return Err(());
                }
                let mut target = vec![Word::from_raw("git", true)];
                target.extend(words.into_iter().map(|word| Word::from_raw(word, true)));
                target.extend_from_slice(&args[1..]);
                result.literal_argv(&target, true)?;
            }
        }
    }
    Ok(())
}

fn git_config_value<'a>(
    args: &mut Words<'a>,
    attached: Option<(&'a str, bool)>,
) -> Known<(&'a str, bool)> {
    if let Some(value) = attached {
        return Ok(value);
    }
    let arg = scalar(args, 0)?;
    *args = &args[1..];
    if let Some(value) = arg.as_deref() {
        Ok((value, true))
    } else {
        Ok((arg.scalar_prefix().ok_or(())?, false))
    }
}

fn git_inert_or_alias(pair: &str) -> Known<()> {
    let (key, _) = pair.split_once('=').ok_or(())?;
    let key = key.to_ascii_lowercase();
    if key.starts_with("alias.") || git_options::inert_key(&key) {
        Ok(())
    } else {
        Err(())
    }
}

fn inspect_git_alias<'a>(
    pair: &'a str,
    literal: bool,
    from_env: bool,
    aliases: &mut Vec<(&'a str, Option<&'a str>)>,
    result: &mut Delegation,
) -> Known<()> {
    if let Some((key, value)) = pair.split_once('=') {
        if key
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("alias."))
        {
            let value = (literal && !from_env).then_some(value);
            // A configured shell alias stays unreadable. A literal action can
            // still reach deny rules when its alias is invoked below.
            result.unreadable |= value.is_none_or(|value| value.starts_with('!'));
            aliases.push((&key[6..], value));
        } else if !literal && key.is_empty() {
            return Err(());
        }
    } else if !literal {
        // A whole dynamic pair can name a code-bearing key.
        return Err(());
    }
    Ok(())
}

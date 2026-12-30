//! Refusal of `pkill`, `killall` and `kill` forms that end far more programs
//! than the caller meant.
//!
//! All agents run as the same user, so one badly written `pkill` can end
//! other agents' commands, servers and virtual machines. The text check can
//! prove some forms are too broad. A separate process check can look up calls
//! whose arguments are all known before the shell runs.

use super::scan::{collect_commands, parse_tree};
use super::synthetic_load::{command_name, command_word_nodes, executable_words, text};

#[path = "unsafe_kill_lookup.rs"]
mod lookup;
pub use lookup::{lookups, Lookup};

/// `bash -c` scripts nested deeper than this are not read.
const MAX_SCRIPT_DEPTH: usize = 8;

/// Patterns with fewer literal characters match unrelated programs.
const MIN_LITERAL_CHARACTERS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    /// `None` where these programs are not the native way to end a process.
    pub const fn host() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

/// The message to refuse `source` with, or `None` when it may run.
pub fn refusal(source: &str, platform: Platform) -> Option<String> {
    // Parsing every command would add latency to calls that end nothing.
    if !source
        .as_bytes()
        .windows(4)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"kill"))
    {
        return None;
    }
    let mut problems = Vec::new();
    super::scan_limit::within(source, || {
        judge_script(source, platform, 0, &mut Scan::Text(&mut problems));
    });
    problems
        .into_iter()
        .min_by_key(Problem::rank)
        .map(|problem| problem.message())
}

enum Problem {
    OptionAfterPattern { option: String },
    ShortPattern { program: String, pattern: String },
    EveryProgram { program: String },
}

impl Problem {
    /// When several problems are found, the lowest rank is reported.
    fn rank(&self) -> u8 {
        match self {
            Self::OptionAfterPattern { .. } => 0,
            Self::ShortPattern { .. } => 1,
            Self::EveryProgram { .. } => 2,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::OptionAfterPattern { option } => format!(
                "AFT stopped this pkill before it ran: on macOS, everything after the first pattern counts as another pattern, so `{option}` would match unrelated programs. Put the options first, or end your own process by its number."
            ),
            Self::ShortPattern { program, pattern } => format!(
                "AFT stopped this {program} before it ran: the pattern `{pattern}` is so short that it matches unrelated programs. Use a longer pattern, or end your own process by its number."
            ),
            Self::EveryProgram { program } => format!(
                "AFT stopped this {program} before it ran: it would end every program of this user. End your own process by its number."
            ),
        }
    }
}

/// A shell word after quote removal. When the shell computes part of it,
/// `text` is only the fixed beginning, which can still prove that the word is
/// not an option, or which option carries the computed value.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Word {
    text: String,
    complete: bool,
}

impl Word {
    /// Read `raw` as written. A pattern often ends in `$`, as in `"^name$"`,
    /// which is a plain character there, and holds `*` or `[`, which the shell
    /// passes on unchanged unless a file name matches.
    fn read(raw: &str, check_globs: bool) -> Self {
        let requoted = crate::bash_parse::requote_ansi_c(raw);
        let raw = requoted.as_deref().unwrap_or(raw);
        let mut text = String::new();
        let mut quote = None;
        let mut chars = raw.char_indices().peekable();
        while let Some((at, ch)) = chars.next() {
            let computed = match (quote, ch) {
                (Some('\''), '\'') | (Some('"'), '"') => {
                    quote = None;
                    continue;
                }
                (Some('\''), _) => false,
                (_, '`') => true,
                (_, '$') => chars.peek().is_some_and(|&(_, next)| {
                    next.is_ascii_alphanumeric()
                        || "_{(@*#?$!-".contains(next)
                        || (quote.is_none() && matches!(next, '\'' | '"'))
                }),
                (_, '\\') => {
                    match chars.next() {
                        // A backslash before a line end joins the two lines.
                        Some((_, '\n')) => {}
                        Some((_, next)) => {
                            if quote.is_some() && !matches!(next, '$' | '`' | '"' | '\\') {
                                text.push('\\');
                            }
                            text.push(next);
                        }
                        None => text.push('\\'),
                    }
                    continue;
                }
                (Some(_), _) => false,
                (None, '\'' | '"') => {
                    quote = Some(ch);
                    continue;
                }
                (None, '~') => text.is_empty(),
                (None, '{') => raw[at..].contains(',') || raw[at..].contains(".."),
                (None, '(' | ')' | '<' | '>') => true,
                (None, '*' | '?' | '[') if check_globs => true,
                (None, _) => ch.is_whitespace(),
            };
            if computed {
                return Self {
                    text,
                    complete: false,
                };
            }
            text.push(ch);
        }
        Self {
            text,
            complete: quote.is_none(),
        }
    }

    fn literal(&self) -> Option<&str> {
        self.complete.then_some(self.text.as_str())
    }
}

enum Scan<'a> {
    Text(&'a mut Vec<Problem>),
    Lookup(&'a mut Vec<Lookup>),
}

fn judge_script(source: &str, platform: Platform, depth: usize, scan: &mut Scan<'_>) {
    // The checked parse declines text whose heredoc or word boundaries are in
    // doubt, so heredoc data is never mistaken for a command.
    let Some(tree) = parse_tree(source) else {
        return;
    };
    let mut commands = Vec::new();
    collect_commands(tree.root_node(), &mut commands);
    for command in commands {
        let words = command_word_nodes(source, command)
            .into_iter()
            .map(|word| Word::read(text(source, word), matches!(scan, Scan::Lookup(_))))
            .collect();
        judge_command(words, platform, depth, scan);
    }
}

fn judge_command(mut words: Vec<Word>, platform: Platform, depth: usize, scan: &mut Scan<'_>) {
    // macOS volumes ignore letter case, so `PKILL` runs pkill there.
    let fold_case = platform == Platform::MacOs;
    loop {
        let known: Vec<_> = words
            .iter()
            .map(|word| word.literal().map(str::to_owned))
            .collect();
        if matches!(scan, Scan::Lookup(_)) && known.iter().any(Option::is_none) {
            return;
        }
        let Some((known, arguments_from_input)) = executable_words(&known, fold_case) else {
            return;
        };
        // xargs and parallel add or replace arguments with text they read, so
        // the written words don't show what the program receives.
        if arguments_from_input {
            return;
        }
        let Some(name) = command_name(&known, fold_case).map(|name| name.into_owned()) else {
            return;
        };
        // Peeling wrappers changes only the front of the command, so a word
        // the shell computes keeps its distance from the end.
        let count = known.len();
        words = known
            .into_iter()
            .enumerate()
            .map(|(index, word)| match word {
                Some(text) => Word {
                    text,
                    complete: true,
                },
                None => words[words.len() - (count - index)].clone(),
            })
            .collect();
        match name.as_str() {
            "sudo" => match after_sudo(&words) {
                Some(rest) => words = rest,
                None => return,
            },
            "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh" => {
                if let Some(script) = shell_script(&words).filter(|_| depth < MAX_SCRIPT_DEPTH) {
                    judge_script(script, platform, depth + 1, scan);
                }
                return;
            }
            "pkill" | "killall" => {
                let syntax = match (platform, name.as_str()) {
                    (Platform::MacOs, "pkill") => &PKILL_MACOS,
                    (Platform::Linux, "pkill") => &PKILL_LINUX,
                    (Platform::MacOs, _) => &KILLALL_MACOS,
                    (Platform::Linux, _) => &KILLALL_LINUX,
                };
                match scan {
                    Scan::Text(problems) => judge_by_name(&name, &words, syntax, problems),
                    Scan::Lookup(lookups) => {
                        lookups.extend(lookup::translate(&name, &words, syntax, platform));
                    }
                }
                return;
            }
            "kill" => {
                if let Scan::Text(problems) = scan {
                    if kill_targets_every_program(&words) {
                        problems.push(Problem::EveryProgram { program: name });
                    }
                }
                return;
            }
            _ => return,
        }
    }
}

/// The options a program accepts. An option missing here makes the command
/// unknown, so it is not refused.
struct Options {
    flags: &'static str,
    values: &'static str,
    long_flags: &'static [&'static str],
    long_values: &'static [&'static str],
}

impl Options {
    /// Read the option word at `index`: its options with their values, and the
    /// index after them. `None` when it isn't fully understood.
    fn read<'w>(&self, words: &'w [Word], index: usize) -> Option<(Vec<Setting<'w>>, usize)> {
        let word = words.get(index)?;
        if let Some(long) = word.text.strip_prefix("--") {
            if let Some((name, value)) = long.split_once('=') {
                return self
                    .long_values
                    .contains(&name)
                    .then(|| (vec![(name, value)], index + 1));
            }
            if !word.complete {
                return None;
            }
            if self.long_values.contains(&long) {
                let value = words.get(index + 1)?;
                return Some((vec![(long, value.text.as_str())], index + 2));
            }
            return self
                .long_flags
                .contains(&long)
                .then(|| (vec![(long, "")], index + 1));
        }
        let cluster = word.text.strip_prefix('-')?;
        let mut settings = Vec::new();
        for (at, ch) in cluster.char_indices() {
            let (name, attached) = cluster[at..].split_at(ch.len_utf8());
            if self.values.contains(ch) {
                if !attached.is_empty() || !word.complete {
                    settings.push((name, attached));
                    return Some((settings, index + 1));
                }
                settings.push((name, words.get(index + 1)?.text.as_str()));
                return Some((settings, index + 2));
            }
            if !self.flags.contains(ch) {
                return None;
            }
            settings.push((name, ""));
        }
        word.complete.then_some((settings, index + 1))
    }
}

/// An option's name without dashes, and its value.
type Setting<'w> = (&'w str, &'w str);

/// How `pkill` or `killall` reads its command line on one platform.
struct ByNameSyntax {
    options: Options,
    /// macOS stops reading options at the first pattern; Linux keeps reading.
    options_follow_patterns: bool,
    /// pkill on macOS takes `-SIGNAL` only as its first argument.
    signal_only_first: bool,
    /// macOS pkill reads an option after a pattern as one more expression.
    late_option_is_pattern: bool,
    /// Options that make the names regular expressions, or `None` when they
    /// always are.
    expressions: Option<&'static [&'static str]>,
    /// Options that print something and signal no process.
    show_only: &'static [&'static str],
    /// Options that limit the command to a parent, group, terminal, session
    /// or pid file, so a short pattern can't reach unrelated programs.
    limits: &'static [&'static str],
    /// Other options that leave out some of a user's programs.
    narrows: &'static [&'static str],
}

const PKILL_MACOS: ByNameSyntax = ByNameSyntax {
    options: Options {
        // `-l` prints each kill command, and still sends the signal.
        flags: "DILafilnoqvx",
        values: "FGPUdgtu",
        long_flags: &[],
        long_values: &[],
    },
    options_follow_patterns: false,
    signal_only_first: true,
    late_option_is_pattern: true,
    expressions: None,
    show_only: &[],
    limits: &["P", "g", "t", "F"],
    narrows: &["n", "o", "v"],
};

const PKILL_LINUX: ByNameSyntax = ByNameSyntax {
    options: Options {
        flags: "AHLcefimnovx",
        values: "FGOPUgqrstu",
        long_flags: &[
            "count",
            "echo",
            "exact",
            "full",
            "ignore-ancestors",
            "ignore-case",
            "inverse",
            "logpidfile",
            "mrelease",
            "newest",
            "oldest",
            "require-handler",
        ],
        long_values: &[
            "cgroup",
            "env",
            "euid",
            "group",
            "ns",
            "nslist",
            "older",
            "parent",
            "pgroup",
            "pidfile",
            "queue",
            "runstates",
            "session",
            "signal",
            "terminal",
            "uid",
        ],
    },
    options_follow_patterns: true,
    signal_only_first: false,
    late_option_is_pattern: false,
    expressions: None,
    show_only: &[],
    limits: &[
        "P", "g", "t", "F", "s", "parent", "pgroup", "terminal", "pidfile", "session",
    ],
    narrows: &[
        "H",
        "O",
        "n",
        "o",
        "r",
        "v",
        "cgroup",
        "env",
        "inverse",
        "newest",
        "ns",
        "older",
        "oldest",
        "require-handler",
        "runstates",
    ],
};

const KILLALL_MACOS: ByNameSyntax = ByNameSyntax {
    options: Options {
        flags: "Ideglmqsvz",
        values: "ctu",
        long_flags: &[],
        long_values: &[],
    },
    options_follow_patterns: false,
    signal_only_first: false,
    late_option_is_pattern: false,
    expressions: Some(&["m"]),
    show_only: &["d", "l", "s"],
    limits: &["t"],
    narrows: &["c"],
};

const KILLALL_LINUX: ByNameSyntax = ByNameSyntax {
    options: Options {
        flags: "IVegilqrvw",
        values: "Znosuy",
        long_flags: &[
            "exact",
            "ignore-case",
            "interactive",
            "list",
            "process-group",
            "quiet",
            "regexp",
            "verbose",
            "version",
            "wait",
        ],
        long_values: &[
            "context",
            "ns",
            "older-than",
            "signal",
            "user",
            "younger-than",
        ],
    },
    options_follow_patterns: true,
    signal_only_first: false,
    late_option_is_pattern: false,
    expressions: Some(&["r", "regexp"]),
    // `-s` takes a signal name here, unlike on macOS.
    show_only: &["V", "l", "list", "version"],
    limits: &[],
    narrows: &[
        "Z",
        "n",
        "o",
        "y",
        "context",
        "ns",
        "older-than",
        "younger-than",
    ],
};

/// Judge a program that selects processes by pattern or user.
fn judge_by_name(
    program: &str,
    words: &[Word],
    syntax: &ByNameSyntax,
    problems: &mut Vec<Problem>,
) {
    let mut settings = Vec::new();
    let mut signal = None;
    let mut patterns: Vec<&Word> = Vec::new();
    let mut index = 1;
    let mut options_ended = false;
    while let Some(word) = words.get(index) {
        if options_ended {
            patterns.push(word);
            index += 1;
        } else if word.literal() == Some("--") {
            options_ended = true;
            index += 1;
        } else if word.text.is_empty() && !word.complete {
            // The value may be an option that changes what every later word
            // means, or that limits the command.
            return;
        } else if !word.text.starts_with('-') || word.literal() == Some("-") {
            patterns.push(word);
            index += 1;
            options_ended = !syntax.options_follow_patterns;
        } else if let Some(sent) =
            signal_option(word).filter(|_| index == 1 || !syntax.signal_only_first)
        {
            signal = Some(sent);
            index += 1;
        } else if let Some((read, next)) = syntax.options.read(words, index) {
            settings.extend(read);
            index = next;
        } else {
            return;
        }
    }

    let has = |names: &[&str]| settings.iter().any(|(name, _)| names.contains(name));
    // On Linux the signal can also be the value of an option. For pkill `-s`
    // selects a session instead.
    let signal = settings
        .iter()
        .find(|(name, _)| *name == "signal" || (program == "killall" && *name == "s"))
        .map(|(_, value)| *value)
        .or(signal);
    if has(syntax.show_only) || signal.is_some_and(is_null_signal) {
        return;
    }

    if syntax.late_option_is_pattern {
        if let Some(option) = patterns
            .iter()
            .skip(1)
            .find(|word| word.text.starts_with('-'))
        {
            problems.push(Problem::OptionAfterPattern {
                option: option.text.clone(),
            });
        }
    }
    if has(syntax.limits) {
        return;
    }
    if patterns.is_empty() {
        if has(&["u", "U", "euid", "uid", "user"]) && !has(syntax.narrows) {
            problems.push(Problem::EveryProgram {
                program: program.to_owned(),
            });
        }
        return;
    }
    problems.extend(
        patterns
            .iter()
            .enumerate()
            // A misplaced option after a killall name is an exact name that no
            // program has, not a pattern.
            .filter(|(index, word)| {
                program == "pkill" || *index == 0 || !word.text.starts_with('-')
            })
            .filter_map(|(_, word)| word.literal())
            // `killall g++` names exactly one program, so every sign counts.
            .filter_map(|name| {
                let (pattern, literals) = if syntax.expressions.is_none_or(|on| has(on)) {
                    let pattern = shortest_alternative(name);
                    (pattern, literal_characters(pattern))
                } else {
                    (name, name.chars().count())
                };
                (literals < MIN_LITERAL_CHARACTERS).then_some(pattern)
            })
            .map(|pattern| Problem::ShortPattern {
                program: program.to_owned(),
                pattern: pattern.to_owned(),
            }),
    );
}

/// The signal in `-9`, `-KILL` or `-SIGKILL`.
fn signal_option(word: &Word) -> Option<&str> {
    let signal = word.literal()?.strip_prefix('-')?;
    if !signal.is_empty() && signal.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(signal);
    }
    let name = signal.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    (matches!(
        name,
        "ABRT"
            | "ALRM"
            | "BUS"
            | "CHLD"
            | "CLD"
            | "CONT"
            | "EMT"
            | "EXIT"
            | "FPE"
            | "HUP"
            | "ILL"
            | "INFO"
            | "INT"
            | "IO"
            | "IOT"
            | "KILL"
            | "PIPE"
            | "POLL"
            | "PROF"
            | "PWR"
            | "QUIT"
            | "SEGV"
            | "STKFLT"
            | "STOP"
            | "SYS"
            | "TERM"
            | "TRAP"
            | "TSTP"
            | "TTIN"
            | "TTOU"
            | "URG"
            | "USR1"
            | "USR2"
            | "VTALRM"
            | "WINCH"
            | "XCPU"
            | "XFSZ"
    ) || name.starts_with("RTMIN")
        || name.starts_with("RTMAX"))
    .then_some(signal)
}

/// Signal 0 only checks that a process exists.
fn is_null_signal(signal: &str) -> bool {
    signal == "0" || signal.eq_ignore_ascii_case("EXIT")
}

/// The alternative with the fewest literal characters: in `server|0`, the `0`
/// alone already matches unrelated programs.
fn shortest_alternative(pattern: &str) -> &str {
    let mut alternatives = Vec::new();
    let mut start = 0;
    let mut depth = 0_usize;
    let mut chars = pattern.char_indices();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '[' => {
                class_members(chars.by_ref().map(|(_, ch)| ch));
            }
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                alternatives.push(&pattern[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    alternatives.push(&pattern[start..]);
    alternatives
        .into_iter()
        .min_by_key(|alternative| literal_characters(alternative))
        .unwrap_or(pattern)
}

/// Count the characters a match must contain; alternatives count as their
/// shortest one. A one-character class such as `[n]` in `[n]ode` stands for
/// that character; larger classes don't.
fn literal_characters(pattern: &str) -> usize {
    /// One group: its shortest finished alternative, and the current one.
    #[derive(Default)]
    struct Group {
        shortest: Option<usize>,
        current: usize,
    }
    impl Group {
        fn count(&self) -> usize {
            self.shortest
                .map_or(self.current, |shortest| shortest.min(self.current))
        }
    }
    let mut outer = Vec::new();
    let mut group = Group::default();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '^' | '$' | '.' | '*' | '+' | '?' | ']' | '}' => {}
            '|' => {
                group.shortest = Some(group.count());
                group.current = 0;
            }
            '(' => outer.push(std::mem::take(&mut group)),
            ')' => {
                if let Some(parent) = outer.pop() {
                    let count = group.count();
                    group = parent;
                    group.current += count;
                }
            }
            // `\.` is a plain dot, while `\w` or `\b` is another regex sign.
            '\\' => {
                if chars.next().is_some_and(|next| !next.is_alphanumeric()) {
                    group.current += 1;
                }
            }
            '[' => group.current += usize::from(class_members(chars.by_ref()) == 1),
            '{' => {
                while chars
                    .next_if(|next| next.is_ascii_digit() || *next == ',')
                    .is_some()
                {}
            }
            _ => group.current += 1,
        }
    }
    // An unclosed group is a broken pattern; its text still counts.
    outer.iter().map(Group::count).sum::<usize>() + group.count()
}

/// Read a character class up to its `]` and count its members.
fn class_members(chars: impl Iterator<Item = char>) -> usize {
    let mut members = 0;
    let mut previous = None;
    let mut named = None;
    for member in chars {
        if let Some(sign) = named {
            // A named class such as `[:space:]` has its own `]`.
            if member == ']' && previous == Some(sign) {
                named = None;
            }
        } else if previous == Some('[') && matches!(member, ':' | '.' | '=') {
            named = Some(member);
            members += 1;
            previous = None;
            continue;
        } else if member == ']' && members > 0 {
            break;
        } else {
            members += 1;
        }
        previous = Some(member);
    }
    members
}

/// Whether `kill` gets the target -1, which stands for every process of the
/// user. Before a signal was given, `-1` is the signal HUP instead.
fn kill_targets_every_program(words: &[Word]) -> bool {
    let mut signal = None;
    let mut index = 1;
    while let Some(word) = words.get(index) {
        let Some(argument) = word.literal() else {
            if signal.is_none() {
                // The value may be the signal, or an option such as `-l`.
                return false;
            }
            break;
        };
        match argument {
            "--" => {
                index += 1;
                break;
            }
            "-s" | "-n" | "--signal" => {
                let Some(value) = words.get(index + 1) else {
                    return false;
                };
                signal = Some(value.text.as_str());
                index += 2;
            }
            // These list signals or print process numbers.
            "-l" | "-L" | "-p" => return false,
            _ if argument.starts_with("--signal=") => {
                signal = argument.strip_prefix("--signal=");
                index += 1;
            }
            _ if argument.starts_with("--") => return false,
            _ if argument.starts_with('-') && signal.is_none() => {
                signal = argument.strip_prefix('-');
                index += 1;
            }
            _ => break,
        }
    }
    !signal.is_some_and(is_null_signal)
        && words
            .get(index..)
            .unwrap_or_default()
            .iter()
            .any(|word| word.literal() == Some("-1"))
}

/// The command that sudo runs. `None` when an option isn't understood or makes
/// sudo do something else, such as listing the user's rights.
fn after_sudo(words: &[Word]) -> Option<Vec<Word>> {
    const OPTIONS: Options = Options {
        flags: "AbEHiknPSs",
        values: "CDRTgprtu",
        long_flags: &[
            "askpass",
            "background",
            "login",
            "non-interactive",
            "reset-timestamp",
            "set-home",
            "shell",
            "stdin",
        ],
        long_values: &["chdir", "chroot", "group", "preserve-env", "prompt", "user"],
    };
    let mut index = 1;
    while let Some(word) = words.get(index) {
        if word.literal() == Some("--") {
            index += 1;
            break;
        }
        if !word.text.starts_with('-') {
            break;
        }
        // The bare form of this option takes no value; its `=LIST` form does.
        index = if word.literal() == Some("--preserve-env") {
            index + 1
        } else {
            OPTIONS.read(words, index)?.1
        };
    }
    while words.get(index).is_some_and(|word| word.text.contains('=')) {
        index += 1;
    }
    words.get(index..).map(<[Word]>::to_vec)
}

/// The script text of `bash -c SCRIPT`, when it is literal.
fn shell_script(words: &[Word]) -> Option<&str> {
    const OPTIONS: Options = Options {
        // `-n` is absent: the shell only checks the script's syntax then.
        flags: "BCEHPTabcefhiklmprstuvx",
        values: "Oo",
        long_flags: &["login", "noprofile", "norc", "posix"],
        long_values: &["init-file", "rcfile"],
    };
    let mut runs_text = false;
    let mut index = 1;
    while let Some(word) = words.get(index) {
        if matches!(word.literal(), Some("--" | "-")) {
            index += 1;
            break;
        }
        if !word.text.starts_with('-') {
            break;
        }
        let (settings, next) = OPTIONS.read(words, index)?;
        runs_text |= settings.iter().any(|(name, _)| *name == "c");
        index = next;
    }
    words.get(index).filter(|_| runs_text)?.literal()
}

#[cfg(test)]
#[path = "unsafe_kill_tests.rs"]
mod tests;

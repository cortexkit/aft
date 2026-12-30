use std::borrow::Cow;
use std::fmt::Write;
use std::ops::Range;

use tree_sitter::Node;

use super::scan;

const NAME: &str = "__aft_rm_written";
const HOME_OR_ABOVE: &str = "the home folder or lies above it";
const HOME_CONTENTS: &str = "everything in the home folder";

// Metadata for each suspicious operand precedes `--`; the rest is the
// original argv. Normalize HOME only for a candidate that depends on it.
const GUARD: &str = concat!(
    "__aft_rm_written() { local __aft_mode __aft_path __aft_label __aft_reason ",
    "__aft_home= __aft_rest __aft_part; ",
    "while [ \"$1\" != -- ]; do ",
    "__aft_mode=$1 __aft_path=$2 __aft_label=$3; shift 3; ",
    "case $__aft_mode in home|contents) ",
    "if [ -z \"$__aft_home\" ]; then ",
    "case ${HOME-} in /*) __aft_rest=$HOME;; *) __aft_home=-; continue;; esac; ",
    "while :; do __aft_part=${__aft_rest%%/*}; ",
    "case $__aft_part in ''|.) ;; ..) __aft_home=${__aft_home%/*};; ",
    "*) __aft_home=$__aft_home/$__aft_part;; esac; ",
    "case $__aft_rest in */*) __aft_rest=${__aft_rest#*/};; *) break;; esac; done; ",
    "__aft_home=${__aft_home:-/}; fi; ",
    "case $__aft_home in \"$__aft_path\"|\"$__aft_path\"/*) ",
    "if [ \"$__aft_mode\" = contents ] && [ \"$__aft_home\" = \"$__aft_path\" ]; then ",
    "__aft_reason='everything in the home folder'; ",
    "else __aft_reason='the home folder or lies above it'; fi;; *) continue;; esac;; ",
    "*) __aft_reason=$__aft_mode;; esac; ",
    "__aft_reason=\"rm: \\\"$__aft_label\\\" is $__aft_reason, so nothing was deleted.\"; ",
    "case ${ZSH_VERSION-} in '') command printf '%s\\n' \"$__aft_reason\";; ",
    "*) builtin printf '%s\\n' \"$__aft_reason\";; esac >&2; return 1; done; ",
    "shift; rm \"$@\"; }; ",
);

pub(super) struct Checks<'a> {
    source: &'a str,
    home: Option<String>,
    edits: Vec<(Range<usize>, String)>,
}

impl<'a> Checks<'a> {
    pub(super) fn new(source: &'a str, home: Option<&str>) -> Self {
        Self {
            source,
            home: home
                .map(Cow::Borrowed)
                .or_else(|| std::env::var("HOME").ok().map(Cow::Owned))
                .filter(|home| home.starts_with('/'))
                .map(|home| format!("/{}", reduce(&home, false).join("/"))),
            edits: Vec::new(),
        }
    }

    pub(super) fn add<'tree>(
        &mut self,
        head: Node<'tree>,
        args: impl Iterator<Item = (Node<'tree>, bool)>,
    ) {
        let mut metadata = String::new();
        for (arg, expansion) in args {
            let raw = &self.source[arg.byte_range()];
            let Some(word) = word(raw) else { continue };
            // The argv check already handles a variable followed by a slash.
            // It only loses information when the shell expands a wildcard.
            if expansion && word.star.is_none() {
                continue;
            }
            let Some((reason, path)) = self.classify(&word) else {
                continue;
            };
            let label = scan::unquote(raw).replace(char::is_control, "?");
            write!(
                metadata,
                " {} {} {}",
                quote(reason),
                quote(&path),
                quote(&label)
            )
            .expect("writing to a String cannot fail");
            if let Some(glob) = word.star.filter(|_| !matches!(reason, "home" | "contents")) {
                // This invocation will be refused even if the glob has no
                // matches. Quoting it lets the check run in zsh as well.
                let offset = arg.start_byte() + glob;
                self.edits.push((offset..offset, "\\".to_owned()));
            }
        }
        if !metadata.is_empty() {
            self.edits
                .push((head.byte_range(), format!("{NAME}{metadata} --")));
        }
    }

    fn classify(&self, word: &Word) -> Option<(&'static str, String)> {
        let absolute = word.text.starts_with('/');
        if !absolute && !word.home {
            return None;
        }
        let mut parts = reduce(&word.text, word.home);
        let hidden = parts.last() == Some(&".\0");
        let contents = match (parts.last().copied(), word.star) {
            (Some("\0" | ".\0"), Some(_)) => {
                parts.pop();
                true
            }
            (_, Some(_)) => return None,
            _ => false,
        };
        let fixed = |reason| Some((reason, String::new()));
        if word.home && parts.iter().all(|part| *part == "..") {
            return fixed(if contents && parts.is_empty() {
                HOME_CONTENTS
            } else {
                HOME_OR_ABOVE
            });
        }
        if !absolute || word.home {
            return None;
        }
        match parts.as_slice() {
            [] if !hidden => fixed("the whole computer"),
            [top] if !hidden && system_folder(top) => fixed("a system folder of this computer"),
            _ => {
                let path = format!("/{}", parts.join("/"));
                let known_home = self.home.as_ref().is_some_and(|home| {
                    *home == path
                        || home
                            .strip_prefix(&path)
                            .is_some_and(|tail| tail.starts_with('/'))
                });
                known_home.then_some((if contents { "contents" } else { "home" }, path))
            }
        }
    }

    pub(super) fn apply(mut self, command: Cow<'a, str>, variable_guard: &str) -> Cow<'a, str> {
        if self.edits.is_empty() {
            return if variable_guard.is_empty() {
                command
            } else {
                Cow::Owned(format!("{variable_guard}{command}"))
            };
        }
        let prefix_len = command.len() - self.source.len();
        let mut out = format!("{variable_guard}{GUARD}{}", &command[..prefix_len]);
        self.edits.sort_unstable_by_key(|(range, _)| range.start);
        let mut at = 0;
        for (range, replacement) in self.edits {
            out.push_str(&self.source[at..range.start]);
            out.push_str(&replacement);
            at = range.end;
        }
        out.push_str(&self.source[at..]);
        Cow::Owned(out)
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn reduce(path: &str, relative_to_home: bool) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if !relative_to_home => {}
            _ => parts.push(part),
        }
    }
    parts
}

fn system_folder(name: &str) -> bool {
    matches!(
        name,
        "bin"
            | "boot"
            | "dev"
            | "etc"
            | "home"
            | "lib"
            | "lib32"
            | "lib64"
            | "libx32"
            | "opt"
            | "proc"
            | "root"
            | "run"
            | "sbin"
            | "srv"
            | "sys"
            | "usr"
            | "var"
    ) || cfg!(target_os = "macos")
        && matches!(
            name,
            "Applications" | "Library" | "System" | "Users" | "Volumes" | "cores" | "private"
        )
}

struct Word {
    text: String,
    home: bool,
    star: Option<usize>,
}

// Decode quote removal and the few expansions that can name HOME without
// evaluating anything. Leave all other expansions to the existing argv guard.
fn word(raw: &str) -> Option<Word> {
    if !(raw.contains(['/', '~']) || raw.contains("HOME")) {
        return None;
    }
    let mut word = Word {
        text: String::new(),
        home: false,
        star: None,
    };
    let mut chars = raw.char_indices().peekable();
    let mut quote = None;
    while let Some((at, ch)) = chars.next() {
        match (quote, ch) {
            (Some(q), ch) if q == ch => quote = None,
            (Some('\''), _) => word.text.push(ch),
            (None, '\'' | '"') => quote = Some(ch),
            (_, '\\') => {
                let (_, next) = *chars.peek()?;
                if quote.is_none() || matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                    chars.next();
                    if next != '\n' {
                        word.text.push(next);
                    }
                } else {
                    word.text.push(ch);
                }
            }
            (None, '~') if at == 0 && (raw == "~" || raw.starts_with("~/")) => {
                word.home = true;
            }
            (_, '$') if word.text.is_empty() && !word.home => {
                let tail = &raw[at..];
                let len = if tail.starts_with("${HOME}") {
                    "${HOME}".len()
                } else if tail.strip_prefix("$HOME").is_some_and(|rest| {
                    !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                }) {
                    "$HOME".len()
                } else {
                    return None;
                };
                while chars.peek().is_some_and(|(next, _)| *next < at + len) {
                    chars.next();
                }
                word.home = true;
            }
            (_, '$' | '`' | '\0') | (None, '?' | '[' | '{' | '(') => return None,
            (None, '*') if word.star.is_none() => {
                word.star = Some(at);
                word.text.push('\0');
            }
            (None, '*') => return None,
            _ => word.text.push(ch),
        }
    }
    if quote.is_some() || (word.home && !word.text.is_empty() && !word.text.starts_with('/')) {
        return None;
    }
    Some(word)
}

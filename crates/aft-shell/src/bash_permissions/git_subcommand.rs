//! The subcommand of a Git command that has options before it.
//!
//! `git -C sub reset --hard` runs `git reset --hard` in another folder. A rule
//! such as `git reset *` doesn't match the text as typed, so the permission
//! question also gets the text without these options. The host allows a
//! question only if it allows each of its patterns, and refuses it if it
//! refuses one of them.

use super::arity;
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};

/// Global options with a value in the next word. All but `-C` also take it
/// after `=`.
pub(super) const VALUE_OPTIONS: [&str; 5] = [
    "-C",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
];

/// Global options without a value that leave the subcommand and its meaning
/// as they are. `--help`, for example, is not one: it shows a manual page.
pub(super) const FLAGS: [&str; 12] = [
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
];

/// Whether `word` starts with a value option and `=`.
pub(super) fn attached_value(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(option, _)| option.starts_with("--") && VALUE_OPTIONS.contains(&option))
}

/// Where the subcommand is in the words of a Git command, when only options
/// listed above come before it. `None` when no option does.
fn subcommand(words: &[String], literal: impl Fn(&str) -> Option<String>) -> Option<usize> {
    let mut index = 1;
    loop {
        let word = words.get(index)?;
        let Some(text) = literal(word) else {
            // Only the value can be computed, as in `--git-dir="$DIR"`.
            if !attached_value(&decode_literal_prefix(word)) {
                return None;
            }
            index += 1;
            continue;
        };
        if VALUE_OPTIONS.contains(&text.as_str()) {
            index += 2;
        } else if FLAGS.contains(&text.as_str()) || attached_value(&text) {
            index += 1;
        } else {
            return (index > 1 && !text.is_empty() && !text.starts_with('-')).then_some(index);
        }
    }
}

fn push_new(list: &mut Vec<String>, text: String) {
    if !list.contains(&text) {
        list.push(text);
    }
}

/// A Git command in its spellings: each has the same words, `git` first.
pub(super) struct GitCommand<'a> {
    spellings: [&'a [String]; 2],
    subcommand: usize,
    /// How many words a saved answer keeps from the subcommand on.
    kept: usize,
}

impl<'a> GitCommand<'a> {
    /// `typed` are the words as Bash source, `normalized` the same words with
    /// one fixed way to quote them.
    pub(super) fn bash(typed: &'a [String], normalized: &'a [String]) -> Option<Self> {
        Self::new([typed, normalized], subcommand(typed, decode_literal_word)?)
    }

    /// `raw` are the words as PowerShell source, `words` their values.
    pub(super) fn powershell(raw: &'a [String], words: &'a [String]) -> Option<Self> {
        let at = subcommand(words, |word| Some(word.to_owned()))?;
        Self::new([raw, words], at)
    }

    fn new(spellings: [&'a [String]; 2], subcommand: usize) -> Option<Self> {
        let words: Vec<String> = std::iter::once("git".to_owned())
            .chain(spellings[1].get(subcommand..)?.iter().cloned())
            .collect();
        Some(Self {
            spellings,
            subcommand,
            kept: arity::prefix(&words).len() - 1,
        })
    }

    /// Adds the texts of the command without the options before the
    /// subcommand. `head` is the program's name in the patterns.
    pub(super) fn add_patterns(&self, head: &str, patterns: &mut Vec<String>) {
        // A pattern can have more text than the words, such as a redirect
        // that a rule names.
        let longer: Vec<String> = self
            .spellings
            .iter()
            .flat_map(|words| {
                let options = format!("{head} {} ", words[1..self.subcommand].join(" "));
                patterns
                    .iter()
                    .filter_map(|pattern| pattern.strip_prefix(&options))
                    .map(|rest| format!("{head} {rest}"))
                    .collect::<Vec<_>>()
            })
            .collect();
        for words in self.spellings {
            push_new(
                patterns,
                format!("{head} {}", words[self.subcommand..].join(" ")),
            );
        }
        for pattern in longer {
            push_new(patterns, pattern);
        }
    }

    /// What an "always" answer saves: the subcommand alone, and with the
    /// options as typed. The host needs both to allow the same command again,
    /// and neither allows another subcommand.
    pub(super) fn always(&self, head: &str) -> Vec<String> {
        let end = self.subcommand + self.kept;
        let subcommand = self.spellings[1][self.subcommand..end].join(" ");
        let mut always = vec![format!("{head} {subcommand} *")];
        for words in self.spellings {
            let words = words[1..end].join(" ");
            // The host reads `*` and `?` in a folder name as wildcards, which
            // could match another subcommand.
            if !words.contains(['*', '?']) {
                push_new(&mut always, format!("{head} {words} *"));
            }
        }
        always
    }
}
